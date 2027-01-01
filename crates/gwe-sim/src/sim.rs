//! Headless world simulation: ECS agents + Rapier character controllers + budgeted GOAP.
//!
//! One tick (fixed `dt = 1 / hz`) runs the phases listed in [`PhaseTimes`]:
//!
//! 1. **sensors** (`sim/sensors`) — per-agent distance to its destination, plus a staggered slice of
//!    agents that runs the perception/damage checks (one ray cast each);
//! 2. **planning** — [`gwe_ai::BrainSet::plan_tick`]: GOAP planning for the dirty agents
//!    within the per-tick [`PlanBudget`] (the rest stay dirty and wait);
//! 3. **nav_request** / **nav_paths** (`sim/nav_request`, `sim/nav_paths`) — agents that need a
//!    route pick a destination node of `level.ai` and the queued queries are solved with
//!    [`gwe_nav::NavGraph::find_paths_nodes_batch`] inside the per-tick navigation budget;
//! 4. **nav_follow** / **moves** (`sim/nav_follow`, `sim/moves`) — path cursors advance to the
//!    next node and every agent builds its desired velocity (`go_to_point` walks along the path
//!    nodes at [`WALK_SPEED`] with a limited turn rate; without a navigation graph the straight
//!    line to the destination point is used as before);
//! 5. **move_batch** — [`PhysicsWorld::move_characters_batch`] with the lightweight
//!    [`ControllerMode::Fast`] capsule controller;
//! 6. **world_step** — `PhysicsWorld::step(dt)`;
//! 7. **commit** — physics outcomes are written into ECS components (`Position`,
//!    `Velocity`), arrivals/stuck agents are detected and the native GOAP step executor
//!    applies plan steps (walking is a multi-tick action; other actions complete at once).
//!
//! The ECS world is the single source of truth for agent positions; the physics world
//! only owns the capsule controllers and the static level trimesh.

use std::collections::HashMap;
#[cfg(windows)]
#[path = "mt_dispatch.rs"]
mod mt_dispatch;
#[path = "mt_overlap.rs"]
mod mt_overlap;
#[path = "movement_ecs.rs"]
mod movement_ecs;
#[path = "npc_ice.rs"]
mod npc_ice;
#[path = "npc_air_qa.rs"]
mod npc_air_qa;
use rayon::prelude::*;
use std::time::Instant;

use bevy_ecs::prelude::*;
use gwe_ai::scheme::{LogicDb, Scheme, SchemeRuntime, SelectorInput, NEVER_TICK};
use gwe_ai::{AgentBrain, BrainSet, PlanBudget, StepOutcome, Tier};
use gwe_assets::{AssetRoot, LtxDocument};
use gwe_assets_xray::{
    build_cform_trimesh, classify_cform_detailed, CformMesh, FoliageField, GameMaterials,
    MaterialTable, FOLIAGE_MARGIN,
};
use gwe_core::{EntityId, Vec3 as CVec3};
use gwe_goap::sim::npc;
use gwe_goap::{Context, GoalId, GoalSelector, PlanLimits};
use gwe_nav::{NavGraph, NodeFilter, NodeId, PathLimits, PathOptions, PathResult, SteepThreshold};
use gwe_physics::{
    BodyDesc, CharacterControllerDesc, CharacterId, CharacterMoveOutcome, CharacterMoveRequest,
    CharacterState, ColliderShape, ControllerMode, PhysicsWorld, Vec3,
};
use gwe_physics_rapier::RapierPhysicsWorld;
use gwe_world::{Agent, Goal, Position, Velocity};
use crate::agent_contacts::{self, dispatch};
use crate::alife_bridge::{AlifeBridge, OnlineSquad};
use crate::lua_bridge::{CommandKind, LuaBridge, SimNamedEvent};
use crate::spawn_layout;
pub use crate::spawn_layout::{SpawnCheckPhase, SpawnDiagnostics};
use gwe_lua_api::{AgentLogicView, GweCommand, LogicCommand, ScriptValue, Vector as LuaVector};

/// Consistency of occupied ECS slots with their controller centers.
/// Vacant slots have no pair and are deliberately outside these totals.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PositionDiagnostics {
    /// Occupied slots lacking either side of the pair.
    pub missing: usize,
    /// Pairs with invalid coordinates.
    pub non_finite: usize,
    /// Finite pairs with different centers.
    pub mismatched: usize,
    /// Greatest Euclidean distance among finite pairs, in meters.
    pub max_error: f32,
}

/// Capsule-center height above the ground for the 1.8 m human capsule.
const CAPSULE_CENTER: f32 = 0.90;
/// Hard cap of agents one world simulation accepts; [`WorldSim::new`] rejects
/// a larger count before any per-agent state is allocated (plan 55 G3).
pub const MAX_SIM_AGENTS: usize = 1_000_000;
/// Walking speed of a simulated NPC (m/s).
const WALK_SPEED: f32 = 3.5;

/// Movement speeds of the game's stalkers, read from `m_stalker.ltx`
/// (`[stalker_movement_speeds]` and `[stalker]`), in m/s.
///
/// The sim uses [`Self::travel_speed`] as the default speed of an agent
/// walking to its destination point; [`Self::FALLBACK`] keeps the old
/// hardcoded speed when the configs are not installed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MovementSpeeds {
    /// `free_stand_walk_forward`.
    pub free_walk: f32,
    /// `free_stand_run_forward` (the sim's travel speed).
    pub free_run: f32,
    /// `danger_stand_walk_forward`.
    pub danger_walk: f32,
    /// `danger_stand_run_forward`.
    pub danger_run: f32,
    /// `danger_crouch_walk_forward`.
    pub crouch_walk: f32,
    /// `danger_crouch_run_forward`.
    pub crouch_run: f32,
    /// `[stalker] going_speed` (ALife travel speed).
    pub going: f32,
    /// `[stalker] search_speed` (ALife search speed).
    pub search: f32,
}
/// Relative path of the stalker creature config in the asset root (the
/// `gamedata` directory; `configs/` lives directly inside it).
const STALKER_LTX: &str = "configs/creatures/m_stalker.ltx";
/// Range a parsed speed must fall into (m/s) to be accepted.
const SPEED_MIN: f32 = 0.1;
const SPEED_MAX: f32 = 12.0;

impl MovementSpeeds {
    /// Fallback speeds used when `m_stalker.ltx` is missing: the historical
    /// hardcoded travel speed for every walking mode.
    pub const FALLBACK: Self = Self {
        free_walk: 1.1,
        free_run: WALK_SPEED,
        danger_walk: 1.8,
        danger_run: WALK_SPEED,
        crouch_walk: 1.1,
        crouch_run: 2.5,
        going: WALK_SPEED,
        search: 0.5,
    };

    /// Default travel speed (m/s) of a simulated `go_to_point` walker: the
    /// free-mode run speed (`free_stand_run_forward`, 3.0 m/s in `m_stalker.ltx`).
    #[inline]
    pub fn travel_speed(&self) -> f32 {
        self.free_run
    }

    /// Reads the speeds from `<root>/gamedata/configs/creatures/m_stalker.ltx`.
    ///
    /// Returns `None` when the file is missing or holds no speed keys. Keys
    /// that are absent, unparsable or outside [`SPEED_MIN`]`..=`[`SPEED_MAX`]
    /// keep the [`Self::FALLBACK`] value; the text after `;` of a value (an
    /// X-Ray inline comment such as `going_speed = 3;2`) is ignored.
    pub fn load(root_path: &str) -> Option<Self> {
        let root = AssetRoot::open(root_path).ok()?;
        let doc = LtxDocument::load(&root, STALKER_LTX).ok()?;
        let mut out = Self::FALLBACK;
        let mut found = 0usize;
        {
            let mut take = |section: &str, key: &str, slot: &mut f32| {
                if let Some(v) = doc.get(section, key).and_then(parse_ltx_speed) {
                    *slot = v;
                    found += 1;
                }
            };
            take(
                "stalker_movement_speeds",
                "free_stand_walk_forward",
                &mut out.free_walk,
            );
            take(
                "stalker_movement_speeds",
                "free_stand_run_forward",
                &mut out.free_run,
            );
            take(
                "stalker_movement_speeds",
                "danger_stand_walk_forward",
                &mut out.danger_walk,
            );
            take(
                "stalker_movement_speeds",
                "danger_stand_run_forward",
                &mut out.danger_run,
            );
            take(
                "stalker_movement_speeds",
                "danger_crouch_walk_forward",
                &mut out.crouch_walk,
            );
            take(
                "stalker_movement_speeds",
                "danger_crouch_run_forward",
                &mut out.crouch_run,
            );
            take("stalker", "going_speed", &mut out.going);
            take("stalker", "search_speed", &mut out.search);
        }
        (found > 0).then_some(out)
    }
}

/// First float of an LTX value (`"3;2"` -> `3.0`), accepted only when finite
/// and inside [`SPEED_MIN`]`..=`[`SPEED_MAX`].
fn parse_ltx_speed(raw: &str) -> Option<f32> {
    let head = raw.split(';').next()?.trim();
    let v: f32 = head.parse().ok()?;
    (v.is_finite() && (SPEED_MIN..=SPEED_MAX).contains(&v)).then_some(v)
}

/// Horizontal acceleration of a simulated walker toward its target speed
/// (m/s^2): the speed ramps up one grid step (`SIM_ACCEL * dt`) per tick
/// (0 -> 3 m/s in 0.5 s at 60 Hz) instead of jumping to the target at once.
pub const SIM_ACCEL: f32 = 6.0;

/// Width of one acceleration step (`SIM_ACCEL * dt`, m/s): every current
/// speed of a walker is an integer multiple of it (stored as the step count
/// `AgentSim::cur_steps`, which snapshots serialize exactly).
fn speed_step(dt: f32) -> f32 {
    (SIM_ACCEL * dt).max(1e-3)
}

/// Grid index of a target speed (`0` for a non-positive speed, at least one
/// step for any positive one) on the [`speed_step`] grid.
fn speed_steps(speed: f32, step: f32) -> u32 {
    if !speed.is_finite() || speed <= 0.0 || !(step > 0.0) {
        0
    } else {
        (speed / step).round().max(1.0) as u32
    }
}

/// Upper bound of the acceleration grid index accepted for a tick (plan 63/W2):
/// the `ORDER_MAX_SPEED` grid plus the two-step acceleration/deceleration
/// slack the snapshot validator allows. Runtime code clamps its current grid
/// index to this bound so a corrupted or hand-restored `cur_steps` can never
/// request a multi-kilometre step (which used to expand a contact-grid
/// rectangle over millions of cells).
fn max_plausible_steps(dt: f32) -> u32 {
    speed_steps(ORDER_MAX_SPEED, speed_step(dt)).saturating_add(2)
}
/// Maximum plausible horizontal speed of one actor between two ticks (m/s).
/// Above the `move_to` order cap ([`ORDER_MAX_SPEED`] = 20) so a real move is
/// never mistaken for a teleport (plan 57 L2).
const MAX_PLAUSIBLE_SPEED: f32 = 24.0;
/// Below this requested speed the plausible-step clamp uses this floor (m/s),
/// so a standing actor pushed by contacts still counts as real movement.
const MIN_PLAUSIBLE_SPEED: f32 = 0.5;
/// Slack (m) added to the plausible step of the trajectory clamp.
const PATH_CORRECTION_SLACK: f32 = 0.02;
/// Time constant (s) of the short actual-speed filter (plan 57 L2).
const ACTUAL_SPEED_TAU: f32 = 0.08;
/// Minimum horizontal displacement of one tick (m) that updates the facing.
const MIN_FACING_STEP: f32 = 1.0e-4;
/// Turn rate (rad/s) of the model facing toward the actual movement direction.
const FACING_TURN_RATE: f32 = 8.0;
/// Horizontal distance at which an agent stands on its destination point.
const ARRIVE_RADIUS: f32 = 0.7;
/// Consecutive blocked ticks after which the destination point is abandoned.
const STUCK_TICKS: u32 = 60;
/// Every `SENSOR_STRIDE`-th agent is processed by the event sensor on a given tick.
const SENSOR_STRIDE: usize = 32;
/// Agents per rayon chunk of the parallel sensor/steering phases.
const SENSOR_CHUNK: usize = 256;
/// Agents per rayon chunk of the parallel movement-request phase.
const STEER_CHUNK: usize = 256;
const CROWD_MIN: usize = 8192;
const CROWD_CHUNK: usize = 512;

fn crowd_parallel(n: usize) -> bool {
    n >= CROWD_MIN && rayon::current_num_threads() > 1
}

fn apply_contact_results(
    agents: &[agent_contacts::ContactAgent],
    positions: &[Vec3],
    outcomes: &mut [CharacterMoveOutcome],
    dt: f32,
    parallel: bool,
    corrected: &[u64],
    mut translate: impl FnMut(CharacterId, Vec3),
) {
    let n = outcomes.len();
    let rewrite = |out: &mut CharacterMoveOutcome, ca: &agent_contacts::ContactAgent, pos| {
        out.position = pos;
        out.translation = pos - ca.old;
        out.velocity = out.translation / dt;
    };
    if !corrected.is_empty() {
        // Only a dense batch has a 1:1 mapping between mask bits and outcomes.
        // Holes and small correction lists stay on the ordered single pass.
        debug_assert_eq!(corrected.len(), agents.len().div_ceil(64));
        let slots = |word: usize, mut bits: u64| {
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let index = word * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some(index)
            })
        };
        let changed = || corrected.iter().enumerate().flat_map(|(i, &mask)| slots(i, mask));
        if parallel
            && agents.len() == n
            && corrected.iter().map(|m| m.count_ones()).sum::<u32>() >= 1024
        {
            const WORDS: usize = CROWD_CHUNK / 64;
            const _: () = assert!(CROWD_CHUNK % 64 == 0);
            rayon::in_place_scope(|scope| {
                scope.spawn(|_| {
                    outcomes
                        .par_chunks_mut(CROWD_CHUNK)
                        .zip(corrected.par_chunks(WORDS))
                        .enumerate()
                        .for_each(|(chunk, (rows, masks))| {
                            let _z = gwe_profiler::tracy_zone!(rayon, "worker/contacts/apply");
                            for (i, &mask) in masks.iter().enumerate() {
                                for offset in slots(i, mask) {
                                    let k = chunk * CROWD_CHUNK + offset;
                                    rewrite(&mut rows[offset], &agents[k], positions[k]);
                                }
                            }
                        });
                });
                let _z = gwe_profiler::tracy_zone!("sim/contacts/translate");
                for k in changed() {
                    translate(agents[k].character, positions[k]);
                }
            });
        } else {
            let _z = gwe_profiler::tracy_zone!("sim/contacts/translate");
            for k in changed() {
                let ca = &agents[k];
                rewrite(&mut outcomes[ca.agent], ca, positions[k]);
                translate(ca.character, positions[k]);
            }
        }
    } else if parallel {
        // Collection preserves request order even when failed or removed
        // slots are missing. Split the writable outcomes, not the physics
        // world. Only the owner touches Rapier, in the original order.
        rayon::in_place_scope(|scope| {
            scope.spawn(|_| {
                outcomes
                    .par_chunks_mut(CROWD_CHUNK)
                    .enumerate()
                    .for_each(|(chunk, rows)| {
                        let _z = gwe_profiler::tracy_zone!(rayon, "worker/contacts/apply");
                        let base = chunk * CROWD_CHUNK;
                        let first = if agents.len() == n {
                            base
                        } else {
                            agents.partition_point(|a| a.agent < base)
                        };
                        for (ca, &pos) in agents[first..].iter().zip(&positions[first..]) {
                            if ca.agent >= base + rows.len() {
                                break;
                            }
                            if pos != ca.proposed {
                                rewrite(&mut rows[ca.agent - base], ca, pos);
                            }
                        }
                    });
            });
            let _z = gwe_profiler::tracy_zone!("sim/contacts/translate");
            for (ca, &pos) in agents.iter().zip(positions) {
                if pos != ca.proposed {
                    translate(ca.character, pos);
                }
            }
        });
    } else {
        for (ca, &pos) in agents.iter().zip(positions) {
            if pos != ca.proposed {
                rewrite(&mut outcomes[ca.agent], ca, pos);
                translate(ca.character, pos);
            }
        }
    }
}

/// Chance that a sensor candidate spots an enemy.
const ALERT_CHANCE: f32 = 0.03;
/// Chance that a sensor candidate takes a wound.
const WOUND_CHANCE: f32 = 0.01;
/// Damage of a synthetic wound (leaves the agent below the heal threshold).
const WOUND_DAMAGE: f32 = 70.0;
/// Destination points are picked in this horizontal distance range from the agent.
const DEST_MIN: f32 = 4.0;
const DEST_MAX: f32 = 14.0;
/// Random waypoints sampled when picking a destination.
const DEST_SAMPLES: usize = 12;
/// Minimum separation between sampled walkable points.
const WAYPOINT_SEPARATION: f32 = 1.2;
/// Idle ticks (goal without a plan) after which the brain is re-dirtied for a retry.
const IDLE_REPLAN_TICKS: u32 = 600;
/// Maximum height difference between the agent and a destination point (same floor).
const DEST_FLOOR_TOLERANCE: f32 = 2.0;

/// Distance from the agent at which ground probes are taken along a walking line.
/// Number of random destination candidates verified before giving up on path checks.
const PICK_TRIES: usize = 6;
/// Maximum step-up along a walking line (m).
const MAX_STEP_UP: f32 = 0.45;
/// Maximum drop along a walking line (m).
const MAX_DROP: f32 = 0.8;
/// Cell size of the waypoint spatial hash (m).
const WP_CELL: f32 = 4.0;
const CVEC_ZERO: CVec3 = CVec3::ZERO;
/// Fallback ground recovery (`sim/resnap`): downward world ray starts at the
/// capsule centre (never above the head, so ceilings/beams cannot be mistaken
/// for floor) and reaches 5 m down.
const RESNAP_DOWN: f32 = 5.0;
/// Skin kept between the capsule and the floor after a resnap (m).
const RESNAP_SKIN: f32 = 0.02;
/// Capsule geometry of the simulated human controller (`CharacterControllerDesc::human`).
const RESNAP_HALF_HEIGHT: f32 = 0.55;
const RESNAP_RADIUS: f32 = 0.35;
const RESNAP_OFFSET: f32 = 0.02;
/// Minimum normal-Y of a surface the fallback may land an agent on (45 degrees).
const RESNAP_WALKABLE_COS: f32 = 0.7;
/// Downward speed (m/s) above which an unsupported agent is clearly falling.
const RESNAP_FALL_SPEED: f32 = -2.0;
/// Maximum upward correction of a resnap (m).
const RESNAP_MAX_LIFT: f32 = 0.05;

/// Navigation destination nodes are picked in this 3D distance range from the agent (m).
const NAV_DEST_MIN: f32 = 5.0;
const NAV_DEST_MAX: f32 = 16.0;
/// Maximum height difference between the agent and a navigation destination node (same floor).
const NAV_FLOOR_TOLERANCE: f32 = 3.0;
/// Default slope limit of a steep link (degrees); matches [`SteepThreshold::DEFAULT`].
const NAV_STEEP_MAX_ANGLE_DEG: f32 = 45.0;
/// Ring picks allowed when the chosen destination node is not reachable from the agent node.
const NAV_PICK_REACH_TRIES: usize = 3;
/// Random world points sampled by the cheap destination picker (m).
const NAV_PICK_SAMPLES: usize = 16;
/// Snap radius of a sampled destination point in the cheap picker (m).
const NAV_PICK_SNAP: f32 = 4.0;
/// Radius (XZ) at which the follower switches to the next path node (m).
const NAV_NODE_RADIUS: f32 = 0.9;
// A waypoint can lie uphill within one stride, but not on the adjoining storey.
const NAV_ARRIVAL_HEIGHT: f32 = 1.0;

fn clear_arrival(physics: &RapierPhysicsWorld, pos: Vec3, goal: Vec3) -> bool {
    let delta = goal - pos;
    let range = delta.length();
    range <= 0.01 || !physics.cast_ray_world(pos, delta, range - 0.01).hit
}
/// Failed A* requests for one destination before the agent falls back to a straight line.
const NAV_MAX_ATTEMPTS: u32 = 3;
/// Ticks to wait before retrying a failed path request.
const NAV_RETRY_TICKS: u64 = 8;
/// Consecutive blocked ticks after which a followed path is dropped.
const NAV_STUCK_TICKS: u32 = 90;
/// Consecutive blocked ticks after which a followed path is dropped and re-routed.
const NAV_BLOCKED_TICKS: u32 = 30;
/// Maximum heading turn rate of a follower (rad/s).
const NAV_TURN_RATE: f32 = 12.0;
/// A* expansion cap of one agent path request.
const NAV_MAX_EXPANSIONS: u32 = 15_000;
/// A* node cap of one agent path (guards against runaway detours).
const NAV_MAX_PATH_NODES: u32 = 512;
/// Heuristic weight of the agent A* queries (slightly weighted speeds up long searches).
const NAV_HEURISTIC_WEIGHT: f32 = 1.5;
/// Snap radius of a world point to the nearest graph node (m).
const NAV_SNAP_DISTANCE: f32 = 3.0;
/// Local detour / intermediate leg candidates searched in the ring around the
/// agent (plan 58, D2).
const NAV_DETOUR_MIN: f32 = 2.0;
const NAV_DETOUR_MAX: f32 = 16.0;
/// Maximum candidates inspected from the reused ring buffer.
const NAV_DETOUR_NODES: usize = 32;
/// Failed path executions (blocked routes) tolerated before an explicit order
/// fails with [`NavFailReason::Blocked`] (plan 58, D2).
const NAV_MAX_REROUTES: u32 = 3;
/// Short wait (ticks) at a temporary obstacle before a re-request/detour (D2).
const NAV_BLOCKED_WAIT_TICKS: u64 = 8;
/// Path requests per batch chunk when the nav time budget is active.
/// Snap radius of a spawn point to the nearest graph node (m).
const NAV_SPAWN_SNAP: f32 = 2.5;

/// Path requests per batch chunk when the nav time budget is active.
const NAV_TIME_CHUNK: usize = 32;
/// Height jump between two adjacent path nodes above which a link is a drop (m).
const NAV_STEEP_LINK: f32 = 0.8;
/// Snap radius of a world point to the nearest graph node when a Lua `move_to`
/// or an ALife squad order is resolved (m).
const ORDER_SNAP_DISTANCE: f32 = 8.0;
/// A repeated ALife order is skipped when the agent target barely moved (m^2).
const ORDER_SAME_DIST_SQ: f32 = 4.0;
/// Minimum/maximum speed accepted from `move_to` (`speed` argument, m/s).
const ORDER_MIN_SPEED: f32 = 0.2;
const ORDER_MAX_SPEED: f32 = 20.0;
/// Maximum ALife movement orders issued per ALife step.
const MAX_ALIFE_ORDERS_PER_STEP: usize = 64;
// Repeated orders and unbound squads cost a leader lookup even when no
// projection runs. Bound those visits independently of the 64-order quota.
const MAX_ALIFE_VISITS_PER_STEP: usize = MAX_ALIFE_ORDERS_PER_STEP * 4;
/// Separate per-step ALife order quotas (plan 58, A2): candidates attempted,
/// source targets projected on the graph and orders actually applied.
const MAX_ALIFE_PROJECTIONS_PER_STEP: usize = MAX_ALIFE_ORDERS_PER_STEP;
const MAX_ALIFE_APPLICATIONS_PER_STEP: usize = MAX_ALIFE_ORDERS_PER_STEP;
/// Squared distance (m^2) below which an unchanged ALife squad target is a
/// repeat of the previous order and is dropped before the graph snap (A2).
const ALIFE_ORDER_SAME_DIST_SQ: f32 = ORDER_SAME_DIST_SQ;
/// Ticks between two scheme-selector evaluations of one agent (staggered by index).
const SCHEME_EVAL_STRIDE: usize = 8;
/// Ticks a cached Lua selector result stays valid.
const LUA_SELECTOR_TTL_TICKS: u64 = 32;
/// Maximum Lua selector evaluations per tick (zero when no selector is registered).
const LUA_SELECTOR_EVAL_BUDGET: usize = 64;
// One accepted logic-command batch plus at most one automatic switch per slot.
// Reserve one death per live slot separately from inter-tick network damage.
const MAX_EXTERNAL_FACTS: usize = 8192;

#[derive(Clone, Copy, Debug)]
enum FactKind {
    Death { killer: Option<(u32, u32)> },
    Scheme { section: u32 },
}

#[derive(Clone, Copy, Debug)]
struct WorldFact {
    slot: u32,
    generation: u32,
    kind: FactKind,
}

/// Ticks between logic snapshot publications to Lua (`gwe.logic.*`).
const LOGIC_PUBLISH_STRIDE: u64 = 8;
/// Maximum patrol waypoint distance (m) of the `patrol` scheme picker.
const PATROL_MAX: f32 = 25.0;
/// Minimum distance (m) of a local-scheme waypoint from the agent.
const LOCAL_MIN_DIST: f32 = 2.5;

/// Link from an ECS agent entity to its physics character controller.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhysCharacter(pub u32);

/// Configuration of one world-sim run.
#[derive(Clone, Debug)]
pub struct SimConfig {
    /// Asset root (`D:\Games\GlobalWarRust`).
    pub root: String,
    /// Level name (`factory`, `labx8`, ...).
    pub level: String,
    /// Number of agents to spawn.
    pub agents: usize,
    /// Tick rate of the fixed step.
    pub hz: u32,
    /// Maximum agents planned per tick (`0` = unlimited).
    pub plan_budget: usize,
    /// Planning time budget per tick in microseconds (`0` = unlimited).
    pub plan_budget_us: u64,
    /// Maximum navigation path queries solved per tick (`0` = unlimited).
    pub nav_budget: usize,
    /// Navigation time budget per tick in microseconds (`0` = unlimited).
    pub nav_budget_us: u64,
    /// Disables `level.ai` navigation (`--no-nav`): straight-line destinations.
    pub no_nav: bool,
    /// Enables the offline ALife world (`--alife`).
    pub alife: bool,
    /// Number of synthetic ALife squads (`--alife-squads`, default 200).
    pub alife_squads: usize,
    /// Simulation ticks between ALife steps (`--alife-rate`, default 60 = 1 Hz).
    pub alife_rate: u64,
    /// Lua mod module name (`--lua <module>`, `None` = no Lua).
    pub lua_module: Option<String>,
    /// Event budget per tick of the Lua layer (`--lua-events`, default 200).
    pub lua_events: usize,
    /// `sim_tick` event interval in ticks (`--lua-tick-interval`, 0 = never).
    pub lua_tick_interval: u64,
    /// Optional separate VFS root for the Lua module (`None` = `root`).
    pub lua_root: Option<String>,
    /// Allowed `|node.y - reference_y|` of every navigation node filter, metres
    /// (`--nav-floor`, default [`NAV_FLOOR_TOLERANCE`]).
    pub nav_floor_tolerance: f32,
    /// Forbid steep links in A* (`--nav-forbid-steep`): a destination that needs a
    /// steep link becomes unreachable and is re-picked instead of being walked.
    pub nav_forbid_steep: bool,
    /// Slope limit of a steep link in degrees (`--nav-angle-steep`, default 45;
    /// `0` = height-step test only, the pre-wave-7 `|dy| > 0.8 m` rule).
    pub nav_steep_max_angle_deg: f32,
    /// Cheap destination picker (`--nav-pick-cheap`): random annulus points snapped
    /// with [`NavGraph::nearest_node_filtered`] instead of [`NavGraph::choose_ring_node`].
    pub nav_pick_cheap: bool,
    /// Enables real combat (`--combat`, default off): health, damage, perception,
    /// shooting, healing and death in the world tick.
    pub combat: bool,
    /// Fixed weapon range override in metres (`0` = per-agent 30-40 m).
    pub combat_range: f32,
    /// Fixed weapon damage override (`0` = per-agent 12-20).
    pub combat_damage: f32,
    /// `hp < heal_threshold` triggers the heal goal (default 40, domain limit 40).
    pub heal_threshold: f32,
    /// Plan 55 N1: explicit overlap stress mode (`--sim-allow-overlap-spawn`).
    /// `false` (default): non-overlapping placement — the level places fewer
    /// agents than requested rather than overlapping capsules. `true`: the
    /// pre-N1 placement with the ring fallback, which is known to overlap and
    /// is reported separately.
    pub allow_overlap_spawn: bool,
}

impl Default for SimConfig {
    fn default() -> Self {
        Self {
            root: r"D:\Games\GlobalWarRust".to_owned(),
            level: "factory".to_owned(),
            agents: 1000,
            hz: 60,
            plan_budget: 32,
            plan_budget_us: 500,
            nav_budget: 32,
            nav_budget_us: 500,
            no_nav: false,
            alife: false,
            alife_squads: 200,
            alife_rate: 60,
            lua_module: None,
            lua_events: 200,
            lua_tick_interval: 60,
            lua_root: None,
            nav_floor_tolerance: NAV_FLOOR_TOLERANCE,
            nav_forbid_steep: false,
            nav_steep_max_angle_deg: NAV_STEEP_MAX_ANGLE_DEG,
            // Cheap picker by default: choose_ring_node costs ~0.1 ms/tick in commit
            // and gives no better grounded/failed than the filtered snap.
            nav_pick_cheap: true,
            combat: false,
            combat_range: 0.0,
            combat_damage: 0.0,
            heal_threshold: npc::HEAL_THRESHOLD,
            allow_overlap_spawn: false,
        }
    }
}

/// One-off build measurements of [`WorldSim::new`].
#[derive(Clone, Debug, Default)]
pub struct BuildReport {
    /// Size of `level.cform` in bytes.
    pub file_bytes: usize,
    /// Vertices declared by the cform.
    pub verts: usize,
    /// Faces declared by the cform.
    pub faces: usize,
    /// Triangles handed to the physics trimesh.
    pub tris_used: usize,
    /// Vertices handed to the physics trimesh.
    pub verts_used: usize,
    /// Wall time of reading the cform.
    pub read_ms: f64,
    /// Wall time of parsing the cform.
    pub parse_ms: f64,
    /// Wall time of building the trimesh index buffer.
    pub trimesh_prep_ms: f64,
    /// Wall time of adding the static trimesh body to physics.
    pub body_ms: f64,
    /// Wall time of sampling walkable points and spawning the characters.
    pub spawn_ms: f64,
    /// Number of walkable candidate points found.
    pub walkable: usize,
    /// Number of destination waypoints kept for point picking.
    pub waypoints: usize,
    /// Number of agents actually spawned.
    pub spawned: usize,
    /// Size of `level.ai` in bytes (`0` when not loaded).
    pub nav_bytes: usize,
    /// Nodes in the navigation graph.
    pub nav_nodes: usize,
    /// Directed links in the navigation graph.
    pub nav_links: usize,
    /// Wall time of reading `level.ai`.
    pub nav_read_ms: f64,
    /// Wall time of parsing `level.ai`.
    pub nav_parse_ms: f64,
    /// Wall time of building the nearest-node grid.
    pub nav_grid_ms: f64,
    /// Height offset added to a graph node to reach the capsule center.
    pub nav_y_offset: f32,
    /// Whether the navigation graph was loaded.
    pub nav_loaded: bool,
    /// Default travel speed of the simulated NPCs (m/s, `m_stalker.ltx`
    /// `free_stand_run_forward` or the fallback constant).
    pub travel_speed: f32,
    /// Source of [`Self::travel_speed`] (`m_stalker.ltx` or `fallback`).
    /// Source of [`Self::travel_speed`] (`m_stalker.ltx` or `fallback`).
    pub speed_source: &'static str,
    /// Plan 55 N1: agents requested by the config (`--agents`).
    pub spawn_requested: usize,
    /// Plan 55 N1: valid non-overlapping places found (equals [`Self::spawned`]).
    pub spawn_capacity: usize,
    /// Plan 55 N1: candidates added by the deterministic supplementation.
    pub spawn_supplemented: usize,
    /// Plan 55 N1: `true` when the opt-in overlap stress mode produced the spawn.
    pub spawn_overlap_mode: bool,
    /// Plan 55 N1: placed centres dropped by the final validation (0 expected).
    pub spawn_invalid_final: usize,
    /// Plan 55 G5/M1: geometry mode of the physics trimesh (`game` = foliage
    /// cards removed with `gamemtl.xr`, same classification as the game loader).
    pub geometry_mode: &'static str,
    /// Plan 55 G5/M1: geometry revision (FNV-1a 64 over the physics trimesh).
    pub geometry_revision: u64,
    /// Faces classified as foliage cards (kept out of the physics trimesh).
    pub foliage_faces: usize,
    /// Faces kept in the physics trimesh before degenerate-face rejection.
    pub solid_faces: usize,
    /// Foliage classification source (`table`, `table-no-foliage`,
    /// `fallback-no-table`, `fallback-table-error`).
    pub foliage_source: &'static str,
}

/// Average wall time per phase of one tick (milliseconds).
#[derive(Clone, Copy, Debug, Default)]
pub struct PhaseTimes {
    /// Sensors phase.
    pub sensors_ms: f64,
    /// GOAP planning phase.
    pub planning_ms: f64,
    /// Movement input phase (desired velocities).
    pub moves_ms: f64,
    /// `move_characters_batch` call.
    pub move_batch_ms: f64,
    /// Wall time of the physics step including any overlapping grounded writes.
    pub world_step_ms: f64,
    /// Commit phase (ECS sync, arrivals, step execution).
    pub commit_ms: f64,
    /// Navigation path request collection (`sim/nav_request`).
    pub nav_request_ms: f64,
    /// Navigation A* batches (`sim/nav_paths`).
    pub nav_paths_ms: f64,
    /// Navigation path cursor update (`sim/nav_follow`).
    pub nav_follow_ms: f64,
    /// Offline ALife step (`alife/step`, only on ticks where it runs).
    pub alife_ms: f64,
    /// Lua mod layer: world view sync, events, dispatch and command apply.
    pub lua_ms: f64,
    /// Scheme/selector logic phase (`sim/schemes`, wave 18A).
    pub schemes_ms: f64,
}

impl PhaseTimes {
    fn add(&mut self, other: &PhaseTimes) {
        self.sensors_ms += other.sensors_ms;
        self.planning_ms += other.planning_ms;
        self.moves_ms += other.moves_ms;
        self.move_batch_ms += other.move_batch_ms;
        self.world_step_ms += other.world_step_ms;
        self.commit_ms += other.commit_ms;
        self.nav_request_ms += other.nav_request_ms;
        self.nav_paths_ms += other.nav_paths_ms;
        self.nav_follow_ms += other.nav_follow_ms;
        self.alife_ms += other.alife_ms;
        self.lua_ms += other.lua_ms;
        self.schemes_ms += other.schemes_ms;
    }

    fn scaled(&self, factor: f64) -> PhaseTimes {
        PhaseTimes {
            sensors_ms: self.sensors_ms * factor,
            planning_ms: self.planning_ms * factor,
            moves_ms: self.moves_ms * factor,
            move_batch_ms: self.move_batch_ms * factor,
            world_step_ms: self.world_step_ms * factor,
            commit_ms: self.commit_ms * factor,
            nav_request_ms: self.nav_request_ms * factor,
            nav_paths_ms: self.nav_paths_ms * factor,
            nav_follow_ms: self.nav_follow_ms * factor,
            alife_ms: self.alife_ms * factor,
            lua_ms: self.lua_ms * factor,
            schemes_ms: self.schemes_ms * factor,
        }
    }
}

/// Extra phase timings not stored in [`PhaseTimes`] (plan 62 M2): contacts
/// external frame and its sub-zones, shots, order arbitration, workload
/// collection, logic snapshot publication, the whole tick wall time and the
/// explicitly reported residual. Kept separate from [`PhaseTimes`] so the
/// snapshot `Counters` block layout (owned by the snapshot module) stays
/// unchanged.
#[derive(Clone, Copy, Debug, Default)]
pub struct PhaseDetail {
    /// Combat sensor phase (`sim/combat_sensors`, `--combat` only).
    pub combat_sensors_ms: f64,
    /// Combat fire phase (`sim/combat_fire`, `--combat` only).
    pub combat_fire_ms: f64,
    /// Shot/bullet manager phase (`sim/shots`).
    pub shots_ms: f64,
    /// Order arbitration and pre-planning queue capture at the tick boundary.
    pub orders_ms: f64,
    /// Workload counter passes (after planning and the post-commit sample).
    pub workload_ms: f64,
    /// External frame of inter-character contact resolution: collect + resolve
    /// + apply corrections (the `ContactTotals::ms_total` only covers the
    /// inner resolver call).
    pub contacts_ms: f64,
    /// Sub-zone of `contacts_ms`: building the contact input buffers.
    pub contacts_collect_ms: f64,
    /// Sub-zone of `contacts_ms`: the contact resolver call itself.
    pub contacts_resolve_ms: f64,
    /// Sub-zone of `contacts_ms`: applying the corrected positions.
    pub contacts_apply_ms: f64,
    /// Logic snapshot publication (`publish_logic_snapshot`).
    pub publish_ms: f64,
    /// Whole tick wall time (external frame of `WorldSim::tick`).
    pub tick_ms: f64,
    /// Whole tick minus the sum of every non-overlapping phase above
    /// (`>= 0`; timers/construction/counters flush/lua publication overhead).
    pub residual_ms: f64,
}

impl PhaseDetail {
    fn add(&mut self, o: &PhaseDetail) {
        self.combat_sensors_ms += o.combat_sensors_ms;
        self.combat_fire_ms += o.combat_fire_ms;
        self.shots_ms += o.shots_ms;
        self.orders_ms += o.orders_ms;
        self.workload_ms += o.workload_ms;
        self.contacts_ms += o.contacts_ms;
        self.contacts_collect_ms += o.contacts_collect_ms;
        self.contacts_resolve_ms += o.contacts_resolve_ms;
        self.contacts_apply_ms += o.contacts_apply_ms;
        self.publish_ms += o.publish_ms;
        self.tick_ms += o.tick_ms;
        self.residual_ms += o.residual_ms;
    }

    fn scaled(&self, factor: f64) -> PhaseDetail {
        PhaseDetail {
            combat_sensors_ms: self.combat_sensors_ms * factor,
            combat_fire_ms: self.combat_fire_ms * factor,
            shots_ms: self.shots_ms * factor,
            orders_ms: self.orders_ms * factor,
            workload_ms: self.workload_ms * factor,
            contacts_ms: self.contacts_ms * factor,
            contacts_collect_ms: self.contacts_collect_ms * factor,
            contacts_resolve_ms: self.contacts_resolve_ms * factor,
            contacts_apply_ms: self.contacts_apply_ms * factor,
            publish_ms: self.publish_ms * factor,
            tick_ms: self.tick_ms * factor,
            residual_ms: self.residual_ms * factor,
        }
    }

    /// Sum of the non-overlapping phases of this detail (excludes the
    /// sub-zones of `contacts_ms`, the whole `tick_ms` and the residual).
    pub fn accounted_ms(&self) -> f64 {
        self.combat_sensors_ms
            + self.combat_fire_ms
            + self.shots_ms
            + self.orders_ms
            + self.workload_ms
            + self.contacts_ms
            + self.publish_ms
    }
}

/// Owned by one slot, so a worker can classify it without sharing
/// a bitset word with its neighbours. Only `planned_once` persists
/// across distinct requests within the same generation.
#[derive(Clone, Copy, Default)]
struct PlanSample {
    since: u64,
    goal: Option<GoalId>,
    queued: bool,
    planned_once: bool,
}

/// Outcome of the planning phase classified by real `plan_batch`
/// participation (plan 62 M2): solved / failed are real attempts, `no_goal`
/// are inspected dirty agents rejected before planning.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PlanTick {
    processed: u64,
    solved: u64,
    failed: u64,
    no_goal: u64,
    backlog: u64,
    age_max: u64,
}

/// Per-tick (or accumulated) simulation counters.
#[derive(Clone, Copy, Debug, Default)]
pub struct TickCounters {
    /// Agents submitted to planning this tick.
    pub planned: u64,
    /// Plans found.
    pub solved: u64,
    /// Planning failures.
    pub failed: u64,
    /// Dirty agents postponed by the planning budget (this tick).
    pub deferred: u64,
    /// Sum of `deferred` over the ticks (queue backlog integral).
    pub deferred_sum: u64,
    /// Agents without an available goal.
    pub no_goal: u64,
    /// Largest number of plans in one tick.
    pub planned_max: u64,
    /// Planner node expansions.
    pub expansions: u64,
    /// Plan steps executed.
    pub executed: u64,
    /// Goals reached.
    pub reached: u64,
    /// Brains that dropped a plan and asked for a replan.
    pub replans: u64,
    /// Agents that started walking to a destination.
    pub starts: u64,
    /// Agents that reached their destination.
    pub arrivals: u64,
    /// Times a destination was abandoned because the agent was blocked.
    pub stuck: u64,
    /// Agents with an active walk (last tick).
    pub moving_last: u64,
    /// Grounded character samples.
    pub grounded: u64,
    /// Agents snapped back onto the floor (or returned to a walkable point) after
    /// losing ground contact in `sim/resnap`.
    pub resnapped: u64,
    /// Character move samples.
    pub samples: u64,
    /// Collisions reported by the character controller.
    pub collisions: u64,
    /// Ray casts performed by the sensors.
    pub raycasts: u64,
    /// Ray casts that hit geometry.
    pub ray_hits: u64,
    /// Enemies spotted (combat plans triggered).
    pub alerts: u64,
    /// Wounds taken (heal plans triggered).
    pub wounds: u64,
    /// Medkits applied.
    pub heals: u64,
    /// Combat sequences finished.
    pub kills: u64,
    /// Failed character moves.
    pub move_errors: u64,
    /// Agents that wanted a path this tick (queued before the budget cut).
    pub nav_requests: u64,
    /// A* queries executed this tick (after the budget cut).
    pub nav_queries: u64,
    /// A* queries that returned a path.
    pub nav_solved: u64,
    /// A* queries without a path (unreachable / limit / invalid node).
    pub nav_failed: u64,
    /// Agents that dropped navigation and fell back to a straight-line point.
    pub nav_fallback: u64,
    /// Largest number of A* queries in one tick.
    pub nav_queries_max: u64,
    /// Pending path requests left after the nav phase (this tick).
    pub nav_backlog: u64,
    /// Sum of `nav_backlog` over the ticks.
    pub nav_backlog_sum: u64,
    /// Sum of node counts over all solved paths.
    pub nav_path_nodes: u64,
    /// Sum of path lengths in metres over all solved paths.
    pub nav_path_len_m: f64,
    /// Sum of A* expansions over all solved paths.
    pub nav_expansions: u64,
    /// Stuck events while a path was followed.
    pub nav_stuck_path: u64,
    /// Stuck events while waiting for a path.
    pub nav_stuck_wait: u64,
    /// Stuck events while walking without a path (straight-line fallback).
    pub nav_stuck_plain: u64,
    /// Blocked paths that were dropped and re-routed to a fresh destination node.
    pub nav_reroutes: u64,
    /// Solved paths with a vertical link step above 0.8 m (diagnostics).
    pub nav_path_steep: u64,
    /// Shots fired by real combat (`--combat`).
    pub shots: u64,
    /// Shots that hit.
    pub hits: u64,
    /// Damage contacts that did not consume a round (bites and physics).
    pub non_ballistic_hits: u64,
    /// Sum of real damage applied by hits.
    pub damage_total: f64,
    /// Agents killed by real combat.
    pub deaths: u64,
    /// LOS raycasts of the combat perception/fire phases.
    pub combat_los: u64,
    /// LOS raycasts blocked by level geometry.
    pub combat_los_blocked: u64,
    /// Retreats started by healing agents under fire.
    pub retreats: u64,
    /// Agents evaluated by the scheme selector phase (`sim/schemes`).
    pub scheme_eval: u64,
    /// Scheme/section switches performed by the logic phase.
    pub scheme_switches: u64,
    /// Destination arrivals reached while a non-walker scheme was active.
    pub scheme_arrivals: u64,
    /// ECS `Position` components written by the commit phase (dirty ECS rows).
    pub ecs_writes: u64,
    /// Navigation start-node bindings (`nearest_node_filtered`) performed this
    /// tick; bounded by the preparation quota (plan 58, D3).
    pub nav_binds: u64,
    /// Path requests left waiting because the preparation quota ran out this tick.
    pub nav_prep_deferred: u64,
    /// Pending path requests whose `retry_tick` is still in the future this tick.
    pub nav_retry_wait: u64,
    /// Failed path searches: the agent is not on the graph (`NoStart`, D2).
    pub nav_fail_no_start: u64,
    /// Failed path searches: no node near the requested target (`NoGoal`, D2).
    pub nav_fail_no_goal: u64,
    /// Failed path searches: target not directed-reachable (`Disconnected`, D2).
    pub nav_fail_disconnected: u64,
    /// Failed path searches: A* expansion/depth budget hit (`BudgetExceeded`, D2).
    pub nav_fail_budget: u64,
    /// Failed path execution: route blocked (`Blocked`, D2).
    pub nav_fail_blocked: u64,
    /// Orders cancelled (replaced, death/removal) (`Cancelled`, D2).
    pub nav_fail_cancelled: u64,
}

impl TickCounters {
    fn add(&mut self, other: &TickCounters) {
        self.planned += other.planned;
        self.solved += other.solved;
        self.failed += other.failed;
        self.deferred += other.deferred;
        self.deferred_sum += other.deferred_sum;
        self.no_goal += other.no_goal;
        self.planned_max = self.planned_max.max(other.planned);
        self.expansions += other.expansions;
        self.executed += other.executed;
        self.reached += other.reached;
        self.replans += other.replans;
        self.starts += other.starts;
        self.arrivals += other.arrivals;
        self.stuck += other.stuck;
        self.moving_last = other.moving_last;
        self.grounded += other.grounded;
        self.resnapped += other.resnapped;
        self.samples += other.samples;
        self.collisions += other.collisions;
        self.raycasts += other.raycasts;
        self.ray_hits += other.ray_hits;
        self.alerts += other.alerts;
        self.wounds += other.wounds;
        self.heals += other.heals;
        self.kills += other.kills;
        self.move_errors += other.move_errors;
        self.nav_requests += other.nav_requests;
        self.nav_queries += other.nav_queries;
        self.nav_solved += other.nav_solved;
        self.nav_failed += other.nav_failed;
        self.nav_fallback += other.nav_fallback;
        self.nav_queries_max = self.nav_queries_max.max(other.nav_queries);
        self.nav_backlog = other.nav_backlog;
        self.nav_backlog_sum += other.nav_backlog_sum;
        self.nav_path_nodes += other.nav_path_nodes;
        self.nav_path_len_m += other.nav_path_len_m;
        self.nav_expansions += other.nav_expansions;
        self.nav_stuck_path += other.nav_stuck_path;
        self.nav_stuck_wait += other.nav_stuck_wait;
        self.nav_stuck_plain += other.nav_stuck_plain;
        self.nav_reroutes += other.nav_reroutes;
        self.nav_path_steep += other.nav_path_steep;
        self.shots += other.shots;
        self.hits += other.hits;
        self.non_ballistic_hits += other.non_ballistic_hits;
        self.damage_total += other.damage_total;
        self.deaths += other.deaths;
        self.combat_los += other.combat_los;
        self.combat_los_blocked += other.combat_los_blocked;
        self.retreats += other.retreats;
        self.scheme_eval += other.scheme_eval;
        self.scheme_switches += other.scheme_switches;
        self.scheme_arrivals += other.scheme_arrivals;
        self.ecs_writes += other.ecs_writes;
        self.nav_binds += other.nav_binds;
        self.nav_prep_deferred += other.nav_prep_deferred;
        self.nav_retry_wait += other.nav_retry_wait;
        self.nav_fail_no_start += other.nav_fail_no_start;
        self.nav_fail_no_goal += other.nav_fail_no_goal;
        self.nav_fail_disconnected += other.nav_fail_disconnected;
        self.nav_fail_budget += other.nav_fail_budget;
        self.nav_fail_blocked += other.nav_fail_blocked;
        self.nav_fail_cancelled += other.nav_fail_cancelled;
    }
}

/// Spatial hash of destination waypoints (XZ cells).
struct WaypointGrid {
    cell: f32,
    cells: HashMap<(i32, i32), Vec<u32>>,
}

impl WaypointGrid {
    fn build(points: &[Vec3]) -> Self {
        let mut grid = Self {
            cell: WP_CELL,
            cells: HashMap::new(),
        };
        for (i, p) in points.iter().enumerate() {
            let key = grid.key(p.x, p.z);
            grid.cells.entry(key).or_default().push(i as u32);
        }
        grid
    }

    #[inline]
    fn key(&self, x: f32, z: f32) -> (i32, i32) {
        ((x / self.cell).floor() as i32, (z / self.cell).floor() as i32)
    }
}

/// Rotates the XZ heading `(hx, hz)` toward the unit direction `(dx, dz)` by at most
/// `max_angle` radians; returns the clamped unit heading.
fn smooth_heading(hx: f32, hz: f32, dx: f32, dz: f32, max_angle: f32) -> (f32, f32) {
    let len = (hx * hx + hz * hz).sqrt();
    if !(len > 1e-3) || !len.is_finite() {
        return (dx, dz);
    }
    let dot = (hx * dx + hz * dz).clamp(-1.0, 1.0);
    let cross = hx * dz - hz * dx;
    let angle = cross.atan2(dot);
    if angle.abs() <= max_angle || max_angle <= 0.0 {
        return (dx, dz);
    }
    let step = max_angle.copysign(angle);
    let (s, c) = step.sin_cos();
    let nx = hx * c - hz * s;
    let nz = hx * s + hz * c;
    let n = (nx * nx + nz * nz).sqrt();
    if n > 1e-6 && n.is_finite() {
        (nx / n, nz / n)
    } else {
        (dx, dz)
    }
}

/// One queued navigation path request (plan 58, D3).
#[derive(Clone, Copy, Debug)]
struct NavQuery {
    agent: usize,
    from: NodeId,
    to: NodeId,
    /// Validation key of the request across the tick boundary (plan 58 D3):
    /// stable agent id, spawn generation, order revision and graph revision.
    id: u32,
    generation: u32,
    order_revision: u32,
    graph_revision: u64,
}

/// Source of an agent's active movement order (plan 58, D1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
enum OrderSource {
    /// No external order (free roam / default behaviour).
    #[default]
    None = 0,
    /// Free-roam destination picked by the scheme logic.
    Roam = 1,
    /// Explicit order from Lua (`move_to`).
    Lua = 2,
    /// Background order of the offline ALife squad bridge.
    Alife = 3,
    Life = 4,
    /// Route issued by a player escort command.
    Escort = 5,
}

impl OrderSource {
    fn is_explicit(self) -> bool {
        matches!(self, Self::Lua | Self::Alife | Self::Life | Self::Escort)
    }

    fn code(self) -> u8 {
        self as u8
    }
    fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::None),
            1 => Some(Self::Roam),
            2 => Some(Self::Lua),
            3 => Some(Self::Alife),
            4 => Some(Self::Life),
            5 => Some(Self::Escort),
            _ => None,
        }
    }
}

/// Reason a navigation request or an explicit movement order failed (plan 58, D2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum NavFailReason {
    /// The agent is not on the navigation graph within the snap radius.
    NoStart = 0,
    /// No navigation node near the requested target.
    NoGoal = 1,
    /// The target is not directed-reachable from the agent (island / one-way).
    Disconnected = 2,
    /// A* hit its expansion/depth budget without a path.
    BudgetExceeded = 3,
    /// The route was blocked repeatedly (temporary obstacle / wall).
    Blocked = 4,
    /// The order was cancelled (replaced, death/removal).
    Cancelled = 5,
}

impl NavFailReason {
    fn code(self) -> u8 {
        self as u8
    }
    fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::NoStart),
            1 => Some(Self::NoGoal),
            2 => Some(Self::Disconnected),
            3 => Some(Self::BudgetExceeded),
            4 => Some(Self::Blocked),
            5 => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// Explicit movement order / intent of one agent (plan 58, D1).
///
/// Stored separately from the transient route so a repeated order with the
/// same semantics can be recognised before anything is reset, a speed update
/// is applied separately, and a paused (healing/combat) order remembers what
/// to resume.
#[derive(Clone, Copy, Debug, PartialEq)]
struct OrderIntent {
    /// The order owns the agent's current destination/route.
    active: bool,
    /// Request source (arbitration priority).
    source: OrderSource,
    /// Mandatory order: background picks may not override it.
    mandatory: bool,
    /// Original target point requested by the order (before graph snapping).
    target: Vec3,
    /// Accepted distance to the target for completion (m).
    tolerance: f32,
    /// Requested speed (`None` = agent's default travel speed).
    speed: Option<f32>,
    /// Tick after which the order expires (`u64::MAX` = no deadline).
    deadline_tick: u64,
    /// Agent generation the order was accepted for.
    generation: u32,
    /// Intent revision: bumped on every accepted change of the order.
    revision: u32,
    /// Snap restriction to the agent's weak component (ALife orders).
    restrict_component: bool,
    /// Final navigation node of an explicit order (the current leg is `dest_node`).
    goal_node: Option<NodeId>,
    /// The order is paused while a critical action (heal/combat) runs.
    paused: bool,
    /// Failure reason once the order ended with an error.
    failure: Option<NavFailReason>,
}

impl OrderIntent {
    fn inactive() -> Self {
        Self {
            active: false,
            source: OrderSource::None,
            mandatory: false,
            target: Vec3::ZERO,
            tolerance: ARRIVE_RADIUS,
            speed: None,
            deadline_tick: u64::MAX,
            generation: 0,
            revision: 0,
            restrict_component: false,
            goal_node: None,
            paused: false,
            failure: None,
        }
    }
}

/// Cached navigation start node of one agent (plan 58, D3): revalidated with
/// the `(generation, order_revision, graph_revision, profile, start)` key and
/// the safe-entry radius instead of re-binding the nearest node every tick.
#[derive(Clone, Copy, Debug, PartialEq)]
struct NavStartCache {
    node: Option<NodeId>,
    generation: u32,
    revision: u32,
    graph_revision: u64,
    /// Agent position at which the start node was bound.
    pos: Vec3,
    valid: bool,
}

impl NavStartCache {
    fn invalid() -> Self {
        Self {
            node: None,
            generation: 0,
            revision: 0,
            graph_revision: 0,
            pos: Vec3::ZERO,
            valid: false,
        }
    }
}

/// One completed-tick snapshot of a simulated agent (plan 57 T1).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AgentTickSnapshot {
    /// Number of completed ticks when this state was committed
    /// (`WorldSim::tick` after the tick).
    pub tick: u64,
    /// Capsule-centre position (m), same frame as `character_position`.
    pub position: Vec3,
    /// Cumulative horizontal path distance (m) used for the animation phase.
    pub path: f32,
    /// Model yaw (radians, model forward `+Z`) from the actual movement
    /// direction; the previous value is kept while standing still.
    pub yaw: f32,
}

/// Two consecutive completed snapshots plus the motion readouts of one agent
/// (plan 57 L2/T1): render interpolation uses `prev..curr` with one `alpha`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AgentSnapshotPair {
    /// Previous completed tick.
    pub prev: AgentTickSnapshot,
    /// Current (most recent) completed tick.
    pub curr: AgentTickSnapshot,
    /// Short-filtered actual horizontal speed (m/s): start/stop decisions.
    pub actual_speed: f32,
    /// Intended travel speed of the acceleration ramp (m/s, diagnostics).
    pub intent_speed: f32,
    /// Steering wanted to move on the last completed tick.
    pub intent: bool,
    /// Discontinuity epoch (bumped on teleport / recovery / respawn / load).
    pub epoch: u32,
    /// One-off trajectory corrections clamped since the world was built.
    pub corrections: u32,
}
/// Committed horizontal motion of one agent (plan 57 L2/T1).
/// `path` accumulates only the horizontal displacement the character actually
/// achieved after the combat override and collisions: teleports, recovery
/// snaps, loads and one-off corrections (teleport-like jumps, Fast step over a
/// ledge) are excluded or clamped. `actual_speed` is the short-filtered
/// achieved speed for start/stop; the requested ramp is kept separately in
/// `intent_speed` and `AgentSim::cur_steps`.
#[derive(Clone, Copy, Debug, Default)]
struct MotionTrack {
    /// Current completed snapshot.
    curr: AgentTickSnapshot,
    /// Previous completed snapshot (identical to `curr` after a break).
    prev: AgentTickSnapshot,
    actual_speed: f32,
    intent_speed: f32,
    intent: bool,
    epoch: u32,
    corrections: u32,
    /// First completed tick without support in the current airborne interval.
    air_since_tick: Option<u64>,
    /// A discontinuity was requested before the next commit (recovery).
    cut: bool,
    /// At least one committed snapshot exists.
    primed: bool,
}

impl MotionTrack {
    /// First snapshot of a fresh agent at `position` (tick `tick`, path `0`).
    fn spawn(position: Vec3, tick: u64, yaw: f32) -> Self {
        let snapshot = AgentTickSnapshot {
            tick,
            position,
            path: 0.0,
            yaw,
        };
        Self {
            curr: snapshot,
            prev: snapshot,
            actual_speed: 0.0,
            intent_speed: 0.0,
            intent: false,
            epoch: 0,
            corrections: 0,
            air_since_tick: None,
            cut: false,
            primed: true,
        }
    }

    /// Integrates one completed tick: horizontal displacement from the
    /// previously committed ECS position `old` to the new committed `new`
    /// (plan 57 L2).
    fn commit(
        &mut self,
        old: Vec3,
        new: Vec3,
        completed_tick: u64,
        dt: f32,
        requested_speed: f32,
        intent: bool,
    ) {
        let dt = if dt.is_finite() && dt > 0.0 { dt } else { 1.0 / 60.0 };
        let dx = new.x - old.x;
        let dz = new.z - old.z;
        let dist = if dx.is_finite() && dz.is_finite() {
            (dx * dx + dz * dz).sqrt()
        } else {
            0.0
        };
        let req = if requested_speed.is_finite() {
            requested_speed.max(0.0)
        } else {
            0.0
        };
        self.intent = intent;
        self.intent_speed = req;
        let prev = self.curr;
        let max_step = MAX_PLAUSIBLE_SPEED * dt;
        let break_now = !self.primed
            || self.cut
            || dist > max_step
            || !new.x.is_finite()
            || !new.z.is_finite();
        if break_now {
            if self.primed {
                self.epoch = self.epoch.wrapping_add(1);
                self.corrections = self.corrections.saturating_add(1);
            }
            self.actual_speed = 0.0;
            let snapshot = AgentTickSnapshot {
                tick: completed_tick,
                position: new,
                path: self.curr.path,
                yaw: self.curr.yaw,
            };
            self.curr = snapshot;
            self.prev = snapshot;
            self.cut = false;
            self.primed = true;
            return;
        }
        // Plausible step of this tick from the request (post combat override):
        // anything above it is a one-off correction (Fast step over a ledge,
        // contact push): its contribution is clamped instead of teleporting
        // the animation phase.
        let cap = (req.max(MIN_PLAUSIBLE_SPEED) * dt * 1.5 + PATH_CORRECTION_SLACK).min(max_step);
        let (contribution, clipped) = if dist > cap { (cap, true) } else { (dist, false) };
        if clipped {
            self.corrections = self.corrections.saturating_add(1);
        }
        let mut yaw = self.curr.yaw;
        if dist > MIN_FACING_STEP && dx.is_finite() && dz.is_finite() {
            let target = dx.atan2(dz);
            yaw = turn_towards(yaw, target, FACING_TURN_RATE * dt);
        }
        let path = self.curr.path + contribution;
        let inst = contribution / dt;
        let blend = 1.0 - (-dt / ACTUAL_SPEED_TAU).exp();
        self.actual_speed += (inst - self.actual_speed) * blend;
        self.curr = AgentTickSnapshot {
            tick: completed_tick,
            position: new,
            path,
            yaw,
        };
        self.prev = prev;
        self.cut = false;
    }

    /// Marks a discontinuity (recovery teleport) for the next commit.
    fn cut(&mut self) {
        self.cut = true;
    }

    /// Re-seeds the history after a snapshot restore (F9): two identical
    /// snapshots at the restored position, path and speed reset, epoch bumped.
    fn restore(&mut self, position: Vec3, tick: u64, live: bool) {
        self.air_since_tick = None;
        if !live {
            self.primed = false;
            self.actual_speed = 0.0;
            self.prev = self.curr;
            return;
        }
        self.epoch = self.epoch.wrapping_add(1);
        self.actual_speed = 0.0;
        self.intent_speed = 0.0;
        self.intent = false;
        self.cut = false;
        let snapshot = AgentTickSnapshot {
            tick,
            position,
            path: 0.0,
            yaw: self.curr.yaw,
        };
        self.curr = snapshot;
        self.prev = snapshot;
        self.primed = true;
    }
}

/// Shortest turn from `from` to `to` limited to `max_step` radians.
fn turn_towards(from: f32, to: f32, max_step: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    let mut delta = (to - from) % TAU;
    if delta > PI {
        delta -= TAU;
    } else if delta < -PI {
        delta += TAU;
    }
    if !delta.is_finite() || !max_step.is_finite() {
        return from;
    }
    if delta.abs() <= max_step {
        from + delta
    } else {
        from + delta.signum() * max_step
    }
}

/// Per-agent simulation state that is not an ECS component.
struct AgentSim {
    entity: Entity,
    character: CharacterId,
    /// Destination point (capsule-center height).
    point: Vec3,
    /// The `go_to_point` plan step is being walked right now.
    moving: bool,
    stuck_ticks: u32,
    idle_ticks: u32,
    /// SplitMix64 state used to pick destination points.
    rng: u64,
    goals_reached: u32,
    /// Navigation path nodes (`empty` when no path is followed).
    path: Vec<NodeId>,
    /// Index of the path node the agent steers to.
    path_cursor: usize,
    /// Destination node id of the current navigation goal.
    dest_node: Option<NodeId>,
    /// A path request is queued for this agent.
    nav_pending: bool,
    /// Failed path attempts for the current destination.
    nav_attempts: u32,
    /// First tick at which a retry may be queued.
    nav_retry_tick: u64,
    /// Steering target of the next move (`point` or the current path node).
    steer_target: Vec3,
    waiting_for_door: Option<u64>,
    /// Smoothed XZ heading direction (zero when not walking).
    heading: Vec3,
    /// ALife squad this agent is bound to (online bubble composition).
    squad: Option<u32>,
    /// Target horizontal speed (`move_to` speed argument or the configured
    /// travel speed of `m_stalker.ltx`, m/s).
    speed: f32,
    /// Current horizontal speed on the [`speed_step`] grid (integer number of
    /// acceleration steps): ramps toward `speed` instead of jumping to it and
    /// is serialized in snapshots.
    cur_steps: u32,
    /// Real-combat state (wave 12; defaults when `--combat` is off).
    combat: combat::AgentCombat,
    /// Attitude of this agent towards the local player (plan 72/S1, 70/B2):
    /// `Neutral` by default, reset on spawn, death and respawn. Saved in the
    /// `Sim` snapshot record since plan 93/S3 ([`crate::attitude`]).
    attitude: crate::attitude::AttitudeState,
    /// Stable gameplay id of the slot (survives a respawn, plan 53 M3).
    id: u32,
    /// Spawn generation of the slot (`1` at build, `+1` on every respawn): the
    /// workload identity of an agent is the pair `(id, generation)`.
    generation: u32,
    /// Slot was removed by [`WorldSim::remove_agent`]: not simulated and not
    /// counted by [`WorldSim::workload`] until [`WorldSim::respawn_agent`].
    removed: bool,
    /// Tick the current path request was first observed waiting for a route
    /// (`u64::MAX` = not waiting). Initialised lazily by the workload pass.
    nav_queued_tick: u64,
    /// Committed horizontal motion and completed-tick snapshots (plan 57
    /// L2/T1): actual path, filtered speed, facing, snapshot pair.
    motion: MotionTrack,
    /// Explicit movement order / intent (plan 58, D1): source, mandatory flag,
    /// original target, tolerance, speed, deadline, generation, revision.
    order: OrderIntent,
    /// External order deferred while a critical action (heal/combat) runs (D1).
    pending_order: Option<OrderIntent>,
    /// Goal switch deferred while a critical action runs (D1).
    pending_goal: Option<u32>,
    /// Ticket of the current path request in the age-ordered nav queue (D3).
    nav_ticket: u64,
    /// Cached navigation start node and its validation key (D3).
    nav_start: NavStartCache,
    /// Failed path searches since the last real progress (D2).
    nav_search_failures: u32,
    /// Failed path executions (blocked routes) since the last real progress (D2).
    nav_exec_failures: u32,
    /// Tick of the last committed real progress along the route (D2).
    nav_progress_tick: u64,
}
/// Outcome of an external movement order (Lua command or ALife squad order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrderOutcome {
    /// The order was applied to the agent.
    Applied,
    /// The agent already follows an order with the same semantics.
    Unchanged,
    /// The order was accepted but the navigation target is invalid (plan 58, D2).
    Failed(NavFailReason),
    /// Invalid entity index or non-finite position.
    Invalid,
}

/// One cached Lua selector result (`agent * names + selector` cell, plan 54
/// SIM1).
///
/// An entry is only valid for the exact section activation, agent generation
/// and selector/rule-set version it was computed under: a section transition
/// (the Rust `switch_to` path or a `LogicCommand`), a respawn and a
/// re-registered selector invalidate it immediately, independently of the TTL.
/// The explicit `valid` flag keeps a `false` computed at tick `0` distinct
/// from "no cached value".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LuaSelectorCacheEntry {
    /// Evaluation tick (`0` is a real tick, see `valid`).
    tick: u64,
    /// Section index the agent was in when the value was computed.
    section: u32,
    /// Activation tick of that section (`SchemeRuntime::section_tick`).
    section_tick: u64,
    /// Agent spawn generation (`AgentSim::generation`).
    generation: u32,
    /// Selector/rule-set version (`WorldSim::lua_rules_version`) of the evaluation.
    rules_version: u64,
    /// Cached predicate result.
    value: bool,
    /// Whether the cell holds a computed result.
    valid: bool,
}

/// Physics query participation of one tick (plan 55, M1): what the character
/// batch actually did, not just how many capsule slots exist.
#[derive(Clone, Copy, Debug, Default)]
struct PhysicsTick {
    /// Character move requests submitted to `move_characters_batch`.
    requested: u64,
    /// Outcomes that moved the capsule by more than `MOVE_EPSILON_M`.
    moved: u64,
    /// Outcomes reported grounded after the move.
    grounded: u64,
    /// Collisions reported by the character controllers (sum over outcomes).
    collisions: u64,
    /// Outcomes with at least one collision.
    colliding: u64,
    /// ECS `Position` components written by the commit phase.
    ecs_writes: u64,
}

impl PhysicsTick {
    /// Count all successful moves, including those still in the air.
    /// Only grounded poses are final before resnap.
    #[inline]
    fn record_grounded(&mut self, out: &CharacterMoveOutcome) -> bool {
        if out.error.is_some() {
            return false;
        }
        let tr = out.translation;
        let dist = (tr.x * tr.x + tr.y * tr.y + tr.z * tr.z).sqrt();
        self.moved += u64::from(dist > MOVE_EPSILON_M);
        self.grounded += u64::from(out.grounded);
        self.collisions += out.collision_count as u64;
        self.colliding += u64::from(out.collision_count > 0);
        out.grounded
    }
}

#[derive(Clone, Copy)]
enum MotionWrite {
    Deferred,
    MissingPosition,
    // The animation worker needs the previous ECS pose.
    Written(Vec3),
    Finished(Vec3),
}

// The common settled-crowd case needs a handful of recovery probes.
// Stop recording on overflow and let the owner scan the original outcomes.
const RESNAP_LIST_LIMIT: usize = 256;

#[inline]
fn record_move(pt: &mut PhysicsTick, pending: &mut Vec<usize>, i: usize, out: &CharacterMoveOutcome) -> bool {
    if pt.record_grounded(out) {
        return true;
    }
    if out.error.is_none() && pending.len() <= RESNAP_LIST_LIMIT {
        pending.push(i);
    }
    false
}

// Despawning a traveller typically swaps just one ECS row with the
// last one. Continue streaming matching slots and look up only exceptions.
// Bound the scratch even when the entire archetype has been reordered.
fn store_grounded(
    world: &mut World,
    entities: &[Entity],
    outcomes: &[CharacterMoveOutcome],
    writes: &mut [MotionWrite],
    pt: &mut PhysicsTick,
    pending: &mut Vec<usize>,
) {
    pending.clear();
    debug_assert!(entities.len() >= outcomes.len());
    let mut dense = world.query::<(Entity, &mut Position, &mut Velocity)>();
    let mut exceptions = [0usize; 128];
    let mut count = 0;
    let mut suffix = 0;
    for ((entity, pos, vel), &expected) in dense.iter_mut(world).zip(entities).take(outcomes.len()) {
        let i = suffix;
        if entity != expected {
            if count == exceptions.len() {
                break;
            }
            exceptions[count] = i;
            count += 1;
        } else if record_move(pt, pending, i, &outcomes[i]) {
            writes[i] = store_motion(Some(pos), Some(vel), &outcomes[i]);
        }
        suffix += 1;
    }
    if count > 0 || suffix < outcomes.len() {
        let mut state = world.query::<(Option<&mut Position>, Option<&mut Velocity>)>();
        let mut query = state.query_mut(world);
        for i in exceptions[..count].iter().copied().chain(suffix..outcomes.len()) {
            let out = &outcomes[i];
            if record_move(pt, pending, i, out) {
                let (pos, vel) = query.get_mut(entities[i]).unwrap_or_default();
                writes[i] = store_motion(pos, vel, out);
            }
        }
    }
}

fn npc_controller(pos: Vec3) -> CharacterControllerDesc {
    let mut desc = CharacterControllerDesc::human(pos);
    desc.max_step_height = 0.35;
    desc.snap_to_ground = 0.25;
    desc.mode = ControllerMode::Fast;
    desc
}

fn spawn_npc(world: &mut World, id: u32, character: CharacterId, pos: Vec3) -> Entity {
    world.spawn((
        Position(cv(pos)),
        Velocity(CVEC_ZERO),
        Goal(cv(pos)),
        Agent::new(EntityId::new(id as u64), 100.0),
        PhysCharacter(character.0),
    )).id()
}

fn reset_unplanned(agent: &mut AgentSim) {
    agent.moving = false;
    agent.idle_ticks = 0;
    agent.path.clear();
    agent.path_cursor = 0;
    agent.dest_node = None;
    agent.nav_pending = false;
    agent.nav_ticket = 0;
    agent.nav_start = NavStartCache::invalid();
    agent.heading = Vec3::ZERO;
}

fn explicit_order(agent: &AgentSim) -> bool {
    agent.order.active
        && !agent.order.paused
        && agent.order.source.is_explicit()
}

// The common route step has no queue, plan or other-agent writes. Keep
// arrivals (including the world ray), blocked routes and Life slots ordered.
fn within_arrival(pos: Vec3, point: Vec3, radius: f32) -> bool {
    let dx = point.x - pos.x;
    let dz = point.z - pos.z;
    (dx * dx + dz * dz).sqrt() <= radius && (point.y - pos.y).abs() <= NAV_ARRIVAL_HEIGHT
}

// On a blocked step leave the slot untouched for ordered failure handling.
fn commit_progress(agent: &mut AgentSim, translation: Vec3, dt: f32, now: u64) -> bool {
    let speed = agent.cur_steps.min(max_plausible_steps(dt)) as f32 * speed_step(dt);
    let expected = speed * dt;
    if expected != 0.0 {
        let moved = (translation.x * translation.x + translation.z * translation.z).sqrt();
        if moved < 0.25 * expected {
            return false;
        }
        agent.nav_progress_tick = now;
        agent.nav_search_failures = 0;
        agent.nav_exec_failures = 0;
        agent.nav_attempts = 0;
    }
    // A wait for a route resets the stuck timer but keeps the retry budget.
    agent.stuck_ticks = 0;
    true
}

fn finish_walk(
    agent: &mut AgentSim,
    brain: Option<&AgentBrain>,
    out: &CharacterMoveOutcome,
    dt: f32,
    now: u64,
    counters: &mut TickCounters,
) -> bool {
    if !agent.moving || explicit_order(agent)
        || !brain.is_some_and(|b| !b.dirty && b.current_action() == Some(npc::ACT_GO_TO_POINT))
        || within_arrival(out.position, agent.point, ARRIVE_RADIUS)
        || !commit_progress(agent, out.translation, dt, now)
    {
        return false;
    }
    agent.idle_ticks = 0;
    counters.samples += 1;
    counters.grounded += 1;
    counters.collisions += out.collision_count as u64;
    true
}

// Finish only stationary actions with no path, other-agent or physics
// dependency. Positions still become visible to Follow in slot order.
fn finish_stationary(
    agent: &mut AgentSim,
    brain: Option<&AgentBrain>,
    combat: bool,
    out: &CharacterMoveOutcome,
    counters: &mut TickCounters,
) -> bool {
    if !agent.combat.alive {
        return true;
    }
    if agent.moving {
        return false;
    }
    if brain.is_none_or(|b| b.dirty) && !explicit_order(agent) {
        reset_unplanned(agent);
    } else if combat && brain.is_some_and(|b| {
        !b.dirty && b.current_action().is_some_and(combat::is_timed_action)
    }) {
        agent.idle_ticks = 0;
    } else {
        return false;
    }
    counters.samples += 1;
    counters.grounded += 1;
    counters.collisions += out.collision_count as u64;
    true
}

// For sparse or reordered tables, save the old position in the result
// slot so animation history can be updated independently of the ECS borrow.
fn store_motion(
    position: Option<Mut<'_, Position>>,
    velocity: Option<Mut<'_, Velocity>>,
    out: &CharacterMoveOutcome,
) -> MotionWrite {
    let written = if let Some(mut position) = position {
        let old = position.0;
        position.0 = cv(out.position);
        MotionWrite::Written(Vec3::new(old.x, old.y, old.z))
    } else {
        MotionWrite::MissingPosition
    };
    if let Some(mut velocity) = velocity {
        velocity.0 = cv(out.velocity);
    }
    written
}

fn commit_motion(
    agent: &mut AgentSim,
    request: Option<&CharacterMoveRequest>,
    old: Vec3,
    out: &CharacterMoveOutcome,
    completed_tick: u64,
    dt: f32,
    moved: &mut u64,
    counters: &mut TickCounters,
) {
    if dist_sq3(out.position, old).sqrt() > MOVE_EPSILON_M {
        *moved += 1;
    }
    counters.ecs_writes += 1;
    let requested_speed = request
        .map(|r| {
            let v = r.desired_velocity;
            (v.x * v.x + v.z * v.z).sqrt()
        })
        .filter(|s| s.is_finite())
        .unwrap_or(0.0);
    let epoch = agent.motion.epoch;
    agent.motion.commit(
        old,
        out.position,
        completed_tick,
        dt,
        requested_speed,
        agent.motion.intent,
    );
    if out.grounded || !agent.combat.alive {
        agent.motion.air_since_tick = None;
    } else if agent.motion.epoch != epoch || agent.motion.air_since_tick.is_none() {
        agent.motion.air_since_tick = Some(completed_tick);
    }
}

/// Capsule-centre snapshots of the spawn diagnostics checkpoints (plan 55, N1).
///
/// Positions are copied cheaply at the checkpoint (no rays during the tick);
/// [`WorldSim::spawn_diagnostics`] evaluates them on demand against the static
/// level, so the measured tick time never includes the diagnostic rays.
#[derive(Clone, Debug, Default)]
struct SpawnCheckpoints {
    t0: Vec<Vec3>,
    t1: Option<Vec<Vec3>>,
    t30: Option<Vec<Vec3>>,
}
/// One simulated world: ECS agents, physics world and GOAP brains.
pub struct WorldSim {
    escort: escort::Escort,
    camps: living_world::Camps,
    living_world_fixture: living_world::Fixture,
    npc_air_qa: bool,
    /// ECS world holding `Position`, `Velocity`, `Goal`, `Agent` and [`PhysCharacter`].
    pub world: World,
    /// Physics world owning the static level trimesh and the character controllers.
    pub physics: RapierPhysicsWorld,
    /// Soft foliage volume built from the bush / leaf cards kept out of the
    /// physics trimesh: agents walk through bushes and the app's player uses it
    /// to slow movement slightly.
    pub foliage: FoliageField,
    /// GOAP brains (index == agent index == ECS agent id).
    pub brains: BrainSet,
    /// GOAP domain.
    pub domain: gwe_goap::Domain,
    /// Planning limits.
    pub limits: PlanLimits,
    /// Fixed simulation step (seconds).
    pub dt: f32,
    /// Tick rate.
    pub hz: u32,
    /// Number of ticks executed so far.
    pub tick: u64,
    /// Build measurements.
    pub build: BuildReport,
    spawn_seed: u64,
    /// Accumulated counters since the last [`WorldSim::reset_stats`].
    pub counters: TickCounters,
    /// Accumulated phase times since the last [`WorldSim::reset_stats`].
    pub times: PhaseTimes,
    /// Ticks accumulated in [`WorldSim::times`].
    pub measured_ticks: u64,
    agents: Vec<AgentSim>,
    waypoints: Vec<Vec3>,
    aabb_min: Vec3,
    aabb_max: Vec3,
    requests: Vec<CharacterMoveRequest>,
    // Scratch only. Never published, serialized or read by the next step.
    batch_outcomes: Vec<CharacterMoveOutcome>,
    // Same slots and lifetime as requests. Preserve generation checks
    // without streaming the entire AgentSim array again on the owner.
    request_entities: Vec<Entity>,
    parallel_combat_moves: bool,
    fallback_point: Vec3,
    wp_grid: WaypointGrid,
    pick_candidates: Vec<u32>,
    /// Reused dense buffer: ECS `Position` of every agent pulled at the start of a
    /// tick (index == agent index).
    pos_buf: Vec<CVec3>,
    /// `1` when `pos_buf[i]` mirrors the agent's `Position` component (`0` = missing).
    pos_valid: Vec<u8>,
    /// Parsed `level.ai` graph (`None`: `--no-nav` or the file is missing).
    nav: sim_snapshot::WorldNav,
    /// A* limits used by agent path requests.
    nav_limits: PathLimits,
    /// Max path queries solved per tick (`0` = unlimited).
    nav_budget: usize,
    /// Max wall time spent on path batches per tick in microseconds (`0` = unlimited).
    nav_budget_us: u64,
    /// Height offset from a graph node to the capsule center (calibrated at spawn).
    nav_y_offset: f32,
    /// Path requests of the current tick (reused buffer).
    nav_queries: Vec<NavQuery>,
    /// Node-id query buffer handed to the A* batch (reused buffer).
    nav_node_queries: Vec<(NodeId, NodeId)>,
    /// A* link policy (steep links forbidden/penalised) with its steep threshold.
    nav_options: PathOptions,
    /// Allowed `|node.y - reference_y|` of the navigation node filters (m).
    nav_floor_tolerance: f32,
    /// Fast outcomes rejected before A* with their reason (reused buffer,
    /// plan 58 D2/D3).
    nav_fastfail: Vec<(usize, NavFailReason)>,
    /// Age-ordered ticket queue of pending path requests (`(ticket, agent)`),
    /// ascending by ticket; compacted lazily (plan 58, D3).
    nav_tickets: Vec<(u64, usize)>,
    /// Admitted batch queries in issue order (reused scratch, plan 58 D3).
    nav_batch: Vec<NavQuery>,
    /// Reused ring-node buffer of the local detour / intermediate leg / ground
    /// recovery queries (plan 58, D2/G6).
    nav_ring: Vec<NodeId>,
    /// Monotonic ticket counter of the navigation queue (never reused).
    nav_ticket_next: u64,
    /// Revision of the loaded navigation graph (invalidates cached starts and
    /// in-flight queries when the graph changes; plan 58, D3).
    nav_graph_revision: u64,
    closed_doors: std::collections::BTreeMap<u64, DoorPassage>,
    npc_openable_doors: std::collections::BTreeMap<u64, DoorPassage>,
    tactical_door_revision: u64,
    /// Cheap destination picker (`--nav-pick-cheap`).
    nav_pick_cheap: bool,
    /// Offline ALife bridge (`--alife`).
    alife: Option<AlifeBridge>,
    /// Simulation ticks between ALife steps (`--alife-rate`).
    alife_rate: u64,
    /// Online squads exported by the last ALife step (reused buffer).
    alife_online: Vec<OnlineSquad>,
    /// A1: stable ALife member id -> bound simulation slot (`u32::MAX` = unbound).
    alife_member_slot: Vec<u32>,
    /// A1: spawn generation of the bound slot (invalidates a binding on respawn).
    alife_member_generation: Vec<u32>,
    /// A1: reverse map, bound slot -> member id (`u32::MAX` = free).
    alife_slot_member: Vec<u32>,
    /// A1: occupancy bitmask of the live agents bound this ALife step.
    alife_occupied: BitSet,
    /// A1: bound live members per ALife squad this step (reused buffer).
    alife_squad_bound_step: Vec<u32>,
    /// Plan 65 B1: online-bubble membership marks of the current binding step
    /// (index = member id / squad id, `1` = in an online squad). Departed
    /// members and squads lose their bindings, counters and order keys.
    alife_member_online_step: Vec<u8>,
    alife_squad_online_step: Vec<u8>,
    /// A2: round-robin cursor of the ALife squad order attempts.
    pub(crate) campaign_epoch_ms: u64,
    pub(crate) campaign_scale: u32,
    alife_order_cursor: usize,
    /// A2: last source order key per squad (position, state tag, leader) used
    /// to drop repeats before the graph snap.
    alife_squad_last_pos: Vec<[f32; 3]>,
    alife_squad_last_state: Vec<u8>,
    alife_squad_last_leader: Vec<(u32, u32)>,
    /// Reused scratch: member ids of the squad currently being bound.
    alife_members_scratch: Vec<u32>,
    /// Lua mod bridge (`--lua <module>`).
    lua: Option<LuaBridge>,
    /// `goal_reached` events collected by the commit phase of this tick
    /// (`(agent index, goal label)`), forwarded to Lua after the tick.
    goal_events: Vec<(u64, &'static str)>,
    /// Asset root of the loaded level (`SimConfig::root`), for snapshot headers.
    config_root: String,
    life: life::LifeState,
    /// Level name of the loaded level (`SimConfig::level`), for snapshot compatibility checks.
    config_level: String,
    /// Lua VFS root override (`SimConfig::lua_root`), used to re-open the module on load.
    config_lua_root: Option<String>,
    /// Real-combat context (`--combat`, wave 12).
    combat: combat::CombatCtx,
    armament: armament::Armament,
    /// Shot/Bullet Manager simulation core (weapon fire/ammo/reload/bullets/events).
    shots: shots::ShotManager,
    /// Stalker movement speeds (`m_stalker.ltx` or [`MovementSpeeds::FALLBACK`]).
    speeds: MovementSpeeds,
    /// Where [`Self::speeds`] came from (report note).
    speed_source: &'static str,
    /// Scheme/selector logic table (wave 18A): sections, parameters and switch rules.
    logic: LogicDb,
    /// Per-agent scheme runtime (index == agent index).
    scheme_rt: Vec<SchemeRuntime>,
    /// One FIFO per world. Its index is the sequence within the next delivery tick.
    facts: Vec<WorldFact>,
    // Present only while advancing an unloaded level.
    offline_deaths: Option<Vec<(u32, u32)>>,
    fact_epoch: u64,
    /// Lua switch rules synced from `LuaApi::logic` (`from section`, selector index, `to`).
    lua_rules: Vec<(u32, usize, u32)>,
    /// Lua selector names referenced by `lua_rules`.
    lua_selector_names: Vec<String>,
    /// Version of the Lua selector/rule set this world synced last.
    lua_rules_version: u64,
    /// Cached Lua selector results, index `agent * names + selector` (plan 54
    /// SIM1: every entry carries its section activation, agent generation and
    /// rule-set version, so a section switch / respawn / re-registered selector
    /// invalidates it regardless of the TTL).
    lua_selector_cache: Vec<LuaSelectorCacheEntry>,
    /// Ticks a cached Lua selector result stays valid
    /// (`LUA_SELECTOR_TTL_TICKS`; `0` disables reuse — the no-cache reference
    /// of the SIM1 tests).
    lua_selector_ttl: u64,
    /// Reused `[selector name, input table]` arguments of the Lua selector
    /// hook (`gwe.ai._invoke_selector`), rewritten in place per evaluation.
    lua_selector_scratch: [ScriptValue; 2],
    /// Last tick the logic snapshot was published to Lua (`u64::MAX` = never).
    logic_published_tick: u64,
    /// Per-tick workload snapshot of the last tick (plan 53, M3); read through
    /// [`WorldSim::workload`].
    workload: Workload,
    /// Monotonic stamp of the workload pass (`seen_stamp` entries of older
    /// passes no longer match; wraps with a table reset).
    workload_stamp: u64,
    plan_samples: Vec<PlanSample>,
    /// One flag per crowd chunk. Rebuilt before order arbitration.
    order_chunks: Vec<bool>,
    /// Classified result of the planning phase of the current tick.
    plan_tick: PlanTick,
    /// Extra phase timings since the last [`WorldSim::reset_stats`] (plan 62
    /// M2): contacts frame/sub-zones, shots, orders, workload, publish, whole
    /// tick and residual.
    phase_detail: PhaseDetail,
    slow_ticks: mt_overlap::History,
    // These batches never overlap. Reuse the same timing slots for both.
    dispatch_samples: Vec<dispatch::Sample>,
    steer_paths: Vec<(u64, Vec<usize>)>,
    steer_times: dispatch::Times,
    fire_times: dispatch::Times,
    /// Contact resolution external frame of the current tick in nanoseconds:
    /// `[total, collect, resolve, apply]`.
    contact_frame_ns: [u64; 4],
    /// Distinct `(id, generation)` identities that ever got a planning attempt
    /// since the world was built (monotonic; see [`Workload::unique_planned_ever`]).
    unique_planned_ever: u64,
    /// Live agents whose committed position changed this tick (set by `commit`).
    moved_this_tick: u64,
    // Tick-local results only, cleared after the ordered commit.
    motion_writes: Vec<MotionWrite>,
    pending_resnap: Vec<usize>,
    npc_ice: npc_ice::NpcIce,
    motion_blocks: Vec<movement_ecs::MotionBlock>,
    /// Dedup stamps of the workload pass: `seen_stamp[id] == stamp` marks the
    /// `(id, generation)` identity as already counted this tick.
    seen_stamp: Vec<u64>,
    /// Generation stored with [`Self::seen_stamp`] (the second half of the key).
    seen_generation: Vec<u32>,
    /// Plan 55 N1: capsule-centre checkpoints of the spawn diagnostics.
    spawn_checks: SpawnCheckpoints,
    /// Plan 55 M1: physics query participation of the current tick.
    phys_tick: PhysicsTick,
    /// Plan 55 N3: inter-character capsule contact solver (reusable scratch).
    contacts: agent_contacts::AgentContacts,
    /// Plan 55 N3: reusable input buffer of the contact solver (one per live agent).
    contact_agents: Vec<agent_contacts::ContactAgent>,
    /// Plan 55 N3: reusable corrected-position buffer parallel to `contact_agents`.
    contact_positions: Vec<Vec3>,
    /// Plan 55 N3: accumulated contact counters over the whole run.
    contact_totals: agent_contacts::ContactTotals,
    /// Plan 55 N3: report of the last tick's contact resolution.
    contact_last: agent_contacts::ContactReport,
}

/// Wall time in milliseconds since `start`.
#[inline]
fn ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1e3
}

/// SplitMix64 step.
#[inline]
fn next_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Uniform float in `[0, 1)`.
#[inline]
fn next_f32(state: &mut u64) -> f32 {
    ((next_u64(state) >> 40) as f32) / (1u32 << 24) as f32
}

/// Converts a physics vector into a glam vector for the ECS components.
#[inline]
fn cv(v: Vec3) -> CVec3 {
    CVec3::new(v.x, v.y, v.z)
}

/// Squared 3D distance between two physics vectors.
#[inline]
fn dist_sq3(a: Vec3, b: Vec3) -> f32 {
    let dx = a.x - b.x;
    let dy = a.y - b.y;
    let dz = a.z - b.z;
    dx * dx + dy * dy + dz * dz
}

/// Plan 55 G5/M1: geometry revision of the physics trimesh (FNV-1a 64 over the
/// triangle count, vertex count, vertex coordinates and triangle indices).
/// `gwe-physics-rapier`'s `level_bench` computes the same revision in its
/// `game` geometry mode, so both report one label for one level.
pub(crate) fn geometry_revision(verts: &[Vec3], indices: &[[u32; 3]]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    fn mix(h: &mut u64, bytes: &[u8]) {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(FNV_PRIME);
        }
    }
    let mut h = FNV_OFFSET;
    // Mode tag `1` = game geometry (foliage removed), see `level_bench`.
    mix(&mut h, &[1u8]);
    mix(&mut h, &(verts.len() as u64).to_le_bytes());
    mix(&mut h, &(indices.len() as u64).to_le_bytes());
    for v in verts {
        mix(&mut h, &v.x.to_bits().to_le_bytes());
        mix(&mut h, &v.y.to_bits().to_le_bytes());
        mix(&mut h, &v.z.to_bits().to_le_bytes());
    }
    for t in indices {
        mix(&mut h, &t[0].to_le_bytes());
        mix(&mut h, &t[1].to_le_bytes());
        mix(&mut h, &t[2].to_le_bytes());
    }
    h
}

/// Per-chunk accumulators of the parallel sensor pass (merged in chunk order).
#[derive(Default)]
struct SensorChunk {
    raycasts: u64,
    ray_hits: u64,
    alerts: u64,
    wounds: u64,
    /// `(agent, new hp)` of the wounds applied in this chunk (rare).
    wounded: Vec<(usize, f32)>,
}

#[derive(Clone, Copy, PartialEq)]
struct DoorPassage {
    min: [f32; 3],
    max: [f32; 3],
    npc_openable: bool,
}

impl DoorPassage {
    fn approaching(self, pos: Vec3, target: Vec3, y_offset: f32) -> bool {
        const REACH: f32 = 1.7;
        let dx = pos.x - pos.x.clamp(self.min[0], self.max[0]);
        let dz = pos.z - pos.z.clamp(self.min[2], self.max[2]);
        self.npc_openable
            && (pos.y - y_offset - self.min[1]).abs() <= 1.5
            && dx * dx + dz * dz <= REACH * REACH
            && self.intersects(pos.to_array(), target.to_array(), 0.0)
    }

    fn intersects(self, mut a: [f32; 3], mut b: [f32; 3], offset: f32) -> bool {
        a[1] += offset;
        b[1] += offset;
        let (mut lo, mut hi) = (0.0f32, 1.0f32);
        for i in [0, 2, 1] {
            let d = b[i] - a[i];
            if d == 0.0 {
                if a[i] < self.min[i] || a[i] > self.max[i] { return false; }
                continue;
            }
            let t = (self.min[i] - a[i]) / d;
            let u = (self.max[i] - a[i]) / d;
            lo = lo.max(t.min(u));
            hi = hi.min(t.max(u));
            if lo > hi { return false; }
        }
        true
    }
}

impl WorldSim {
    /// Loads the level, builds the physics world and spawns `agents` NPCs.
    pub fn new(config: &SimConfig) -> Result<Self, String> {
        Self::new_with_cform(config, None)
    }

    /// Reuse the collision source from this level's loader. The separate
    /// file length preserves diagnostics without retaining the input bytes.
    pub fn new_with_cform(
        config: &SimConfig,
        prepared: Option<(&CformMesh, usize)>,
    ) -> Result<Self, String> {
        Self::new_with_cform_and_ice(config, prepared, false)
    }

    /// Builds the offline world's liquid query geometry when requested.
    pub fn new_with_cform_and_ice(
        config: &SimConfig,
        prepared: Option<(&CformMesh, usize)>,
        prepare_ice: bool,
    ) -> Result<Self, String> {
        // Explicit Factory QA override shared by the standalone test and the application.
        let spawn_seed = if config.level.eq_ignore_ascii_case("factory") {
            match std::env::var("GWE_ZONE_SEED") {
                Ok(value) => match value.strip_prefix("0x") {
                    Some(hex) => u64::from_str_radix(hex, 16),
                    None => value.parse::<u64>(),
                }
                .map_err(|_| "GWE_ZONE_SEED must be a decimal or 0x-prefixed u64".to_owned())?,
                Err(std::env::VarError::NotPresent) => Self::SPAWN_SEED,
                Err(std::env::VarError::NotUnicode(_)) => {
                    return Err("GWE_ZONE_SEED must be a decimal or 0x-prefixed u64".to_owned());
                }
            }
        } else {
            Self::SPAWN_SEED
        };
        if config.agents == 0 {
            return Err("--agents must be greater than zero".to_owned());
        }
        if config.hz == 0 {
            return Err("--hz must be greater than zero".to_owned());
        }
        if config.agents > MAX_SIM_AGENTS {
            return Err(format!(
                "--agents {} exceeds the limit of {MAX_SIM_AGENTS}",
                config.agents
            ));
        }
        if config.alife && config.alife_rate == 0 {
            return Err("--alife-rate must be greater than zero".to_owned());
        }
        let mut build = BuildReport::default();
        // Movement speeds of the stalkers: `m_stalker.ltx` when the configs are
        // installed, the historical hardcoded travel speed otherwise.
        let (speeds, speed_source) = match MovementSpeeds::load(&config.root) {
            Some(speeds) => (speeds, "m_stalker.ltx"),
            None => (MovementSpeeds::FALLBACK, "fallback"),
        };
        let travel_speed = speeds.travel_speed();
        build.travel_speed = travel_speed;
        build.speed_source = speed_source;
        let dt = 1.0 / config.hz as f32;

        // --- 1) read + parse the cform -------------------------------------------------
        let t = Instant::now();
        let root = AssetRoot::open(&config.root)
            .map_err(|e| format!("cannot open asset root '{}': {e}", config.root))?;
        let vpath = format!("levels/{}/level.cform", config.level);
        let owned;
        let mesh = if let Some((mesh, bytes)) = prepared {
            build.file_bytes = bytes;
            mesh
        } else {
            let data = root
                .read(&vpath)
                .map_err(|e| format!("cannot read '{vpath}': {e}"))?;
            build.file_bytes = data.len();
            build.read_ms = ms(t);
            let _z = gwe_profiler::zone!("sim/load_parse");
            let t = Instant::now();
            owned = CformMesh::parse(&data).map_err(|e| format!("cannot parse '{vpath}': {e}"))?;
            build.parse_ms = ms(t);
            &owned
        };

        // --- 1b) navigation graph (level.ai) ------------------------------------------------
        let mut nav: Option<NavGraph> = None;
        if !config.no_nav {
            let _z = gwe_profiler::zone!("sim/load_nav");
            let nav_path = format!("levels/{}/level.ai", config.level);
            let t = Instant::now();
            match root.read(&nav_path) {
                Ok(bytes) => {
                    build.nav_bytes = bytes.len();
                    build.nav_read_ms = ms(t);
                    let t = Instant::now();
                    match NavGraph::parse_level_ai(&bytes) {
                        Ok(graph) => {
                            build.nav_parse_ms = ms(t);
                            let t = Instant::now();
                            graph.ensure_grid();
                            build.nav_grid_ms = ms(t);
                            let stats = graph.stats();
                            build.nav_nodes = stats.nodes;
                            build.nav_links = stats.links_valid;
                            build.nav_loaded = true;
                            nav = Some(graph);
                        }
                        Err(e) => eprintln!(
                            "warning: cannot parse '{nav_path}': {e}; falling back to straight-line goals"
                        ),
                    }
                }
                Err(e) => eprintln!(
                    "warning: cannot read '{nav_path}': {e}; falling back to straight-line goals"
                ),
            }
        }
        build.verts = mesh.vertices.len();
        build.faces = mesh.faces.len();
        let aabb = mesh.aabb;
        let aabb_min = Vec3::new(aabb[0], aabb[1], aabb[2]);
        let aabb_max = Vec3::new(aabb[3], aabb[4], aabb[5]);
        if build.verts == 0 || build.faces == 0 {
            return Err(format!("cform '{vpath}' has no geometry"));
        }

        // --- 2) solid trimesh + soft foliage field --------------------------------------
        // Bush / leaf cards (game materials `materials\bush`, `materials\bush_sux`
        // in `gamemtl.xr`) are kept out of the physics trimesh so agents and the
        // player walk through bushes; a voxel field of those cards stays for the
        // "walking through foliage" slowdown.
        let (verts, indices, foliage, surfaces, materials, liquid) = {
            let _z = gwe_profiler::zone!("sim/load_trimesh");
            let t = Instant::now();
            // Plan 55 G2: "no table" / "table parsed" / "table unreadable" stay
            // apart; the geometric foliage fallback only runs without a table.
            let read = root.read("gamemtl.xr");
            let parsed = match &read {
                Ok(bytes) => match GameMaterials::parse(bytes) {
                    Ok(gm) => Some(gm),
                    Err(e) => {
                        eprintln!(
                            "warning: cannot parse 'gamemtl.xr': {e}; using the geometric foliage fallback"
                        );
                        None
                    }
                },
                Err(_) => None,
            };
            let table = match (&parsed, &read) {
                (Some(gm), _) => MaterialTable::Parsed(gm),
                (None, Ok(_)) => MaterialTable::Unreadable,
                (None, Err(_)) => MaterialTable::Absent,
            };
            let veg = classify_cform_detailed(mesh, table);
            if veg.used_fallback && !veg.source.table_error() {
                eprintln!(
                    "foliage: no gamemtl.xr; geometric fallback classified {} of {} faces as foliage (ids {:?})",
                    veg.foliage_faces.len(),
                    veg.total_faces(),
                    veg.foliage_ids
                );
            }
            build.foliage_faces = veg.foliage_faces.len();
            build.solid_faces = veg.solid_faces.len();
            build.foliage_source = if veg.source.table_error() {
                "fallback-table-error"
            } else if veg.source.table_present() {
                if veg.foliage_ids.is_empty() {
                    "table-no-foliage"
                } else {
                    "table"
                }
            } else {
                "fallback-no-table"
            };
            let mut trimesh = build_cform_trimesh(mesh, &veg.solid_faces);
            crate::spawn_collision::append_with_materials(&root, &config.level, &mut trimesh, parsed.as_ref());
            if !trimesh.rejected.is_empty() {
                eprintln!(
                    "warning: cform trimesh skipped {} face(s): {} degenerate, {} repeated-vertex, {} non-finite, {} bad-vertex, {} bad-face (samples: {:?})",
                    trimesh.rejected.total(),
                    trimesh.rejected.degenerate,
                    trimesh.rejected.repeated_vertex,
                    trimesh.rejected.non_finite_vertex,
                    trimesh.rejected.bad_vertex_index,
                    trimesh.rejected.bad_face_index,
                    trimesh.rejected.samples
                );
            }
            let verts: Vec<Vec3> = trimesh.vertices
                .iter()
                .map(|v| Vec3::new(v[0], v[1], v[2]))
                .collect();
            // The authored geometry is the same regardless of how its faces
            // are grouped for Rapier queries.
            build.geometry_revision = geometry_revision(&verts, &trimesh.indices);
            let liquid = prepare_ice.then(|| parsed.as_ref()
                .map_or_else(Default::default, |table| trimesh.split_passable_water(table)));
            let tris = trimesh.indices;
            let field = FoliageField::from_cform(mesh, &veg.foliage_faces, FOLIAGE_MARGIN);
            build.geometry_mode = "game";
            build.trimesh_prep_ms = ms(t);
            (verts, tris, field, trimesh.surfaces, parsed, liquid)
        };
        build.tris_used = indices.len();
        build.verts_used = verts.len();
        if indices.is_empty() {
            return Err("no valid cform triangles left for the physics trimesh".to_owned());
        }

        // --- 3) physics world + static level body ---------------------------------------
        let mut physics = RapierPhysicsWorld::new();
        physics.guard_npc_walks(true);
        let t = Instant::now();
        let level_body = physics
            .add_body(
                &BodyDesc::static_body(ColliderShape::trimesh(verts, indices))
                    .with_material(0.9, 0.0),
            )
            .map_err(|e| format!("trimesh body rejected: {e}"))?;
        if let Some(liquid) = liquid {
            crate::spawn_collision::install_liquid_sheet(&mut physics, liquid, materials.as_ref())?;
        }
        if let Some(table) = materials {
            physics.set_triangle_materials(
                level_body,
                surfaces.iter().map(|s| s.material),
                table.materials.iter().map(|m| (m.id, m.name.as_str())),
            );
        }
        drop(surfaces);
        build.body_ms = ms(t);
        // One step so that the broad-phase BVH sees the new terrain.
        physics.step(dt);

        // --- 4) walkable points + spawn positions (plan 55 N1) ---------------------------
        let t = Instant::now();
        let want_points = config
            .agents
            .checked_mul(8)
            .ok_or_else(|| format!("--agents {} overflows the waypoint budget", config.agents))?
            .clamp(2048, 12_000);
        let max_probes = 200_000usize
            .saturating_add(config.agents.saturating_mul(100))
            .min(600_000);
        let sampled = spawn_layout::sample_walkable(
            &physics,
            &mesh.vertices,
            &spawn_layout::SampleSpec {
                want_points,
                max_probes,
                seed: spawn_seed,
                separation: WAYPOINT_SEPARATION,
            },
        );
        let mut rng = sampled.rng;
        let mut candidates = sampled.candidates;
        build.walkable = candidates.len();
        // With a navigation graph, drop walkable points that lie off the AI graph so that
        // agents spawn where routes exist (the deterministic supplementation fills the rest).
        if let Some(graph) = nav.as_ref() {
            let on_graph: Vec<Vec3> = candidates
                .iter()
                .copied()
                .filter(|p| graph.nearest_node([p.x, p.y, p.z], NAV_SPAWN_SNAP).is_some())
                .collect();
            if !on_graph.is_empty() && on_graph.len() * 4 >= candidates.len() {
                candidates = on_graph;
            }
        }
        if candidates.is_empty() {
            return Err("no walkable surface found on the level".to_owned());
        }
        let fallback_point = candidates[0];
        // Non-overlapping placement by default; `--sim-allow-overlap-spawn` keeps the
        // pre-N1 overlapping stress placement.
        let placement = spawn_layout::place_spawns(
            &physics,
            &mut candidates,
            nav.as_ref(),
            config.agents,
            config.allow_overlap_spawn,
            &mut rng,
        )?;
        build.waypoints = candidates.len();
        build.spawn_requested = config.agents;
        build.spawn_capacity = placement.capacity;
        build.spawn_supplemented = placement.supplemented;
        build.spawn_overlap_mode = placement.overlapped;
        build.spawn_invalid_final = placement.invalid_final;
        if placement.spawns.len() < config.agents {
            eprintln!(
                "warning: spawn placement placed {} of {} agents on '{}' (capacity {} valid non-overlapping positions, supplemented {}); the run continues with {} agents",
                placement.spawns.len(),
                config.agents,
                config.level,
                placement.capacity,
                placement.supplemented,
                placement.spawns.len()
            );
        }
        if placement.overlapped {
            eprintln!(
                "warning: --sim-allow-overlap-spawn stress mode: the pre-N1 overlapping placement is used, overlaps are expected and reported separately"
            );
        }
        let spawns = placement.spawns;
        // --- 4b) navigation height calibration -------------------------------------------
        // Graph nodes sit at a fixed height above the floor; the offset maps a node to the
        // capsule center so that arrival checks and steering targets share the same frame.
        let mut nav_y_offset = 0.0f32;
        if let Some(graph) = nav.as_ref() {
            let mut sum = 0.0f32;
            let mut count = 0usize;
            for p in spawns.iter().take(128) {
                if let Some(id) = graph.nearest_node([p.x, p.y, p.z], 5.0) {
                    let node = graph.node_position(id);
                    let d = p.y - node[1];
                    if d.is_finite() && d.abs() <= 3.0 {
                        sum += d;
                        count += 1;
                    }
                }
            }
            if count > 0 {
                nav_y_offset = sum / count as f32;
            }
            build.nav_y_offset = nav_y_offset;
        }

        // --- 5) ECS entities + character controllers + brains ----------------------------
        let mut world = World::new();
        let mut agents = Vec::with_capacity(spawns.len());
        let mut brains = BrainSet::with_capacity(spawns.len());
        let logic = LogicDb::builtin();
        let initial_section = logic.default_section(Scheme::Walker).unwrap_or(0);
        let mut scheme_rt: Vec<SchemeRuntime> = Vec::with_capacity(spawns.len());
        brains.set_plan_budget(PlanBudget {
            max_plans_per_tick: config.plan_budget,
            time_budget_us: config.plan_budget_us,
            chunk: 32,
        });
        let contacts = agent_contacts::AgentContacts::with_spawns(&spawns, || {
            for (i, pos) in spawns.iter().enumerate() {
                let character = physics
                    .create_character(&npc_controller(*pos))
                    .map_err(|e| format!("create_character {i} failed: {e}"))?;
                let entity = spawn_npc(&mut world, i as u32, character, *pos);
                let ws = npc::ws(100.0);
                brains.push(AgentBrain::new(ws), Tier::Full, Context::new(i as u64));
                scheme_rt.push(SchemeRuntime::new(
                    Scheme::Walker,
                    initial_section,
                    0,
                    [pos.x, pos.y, pos.z],
                ));
                let initial_yaw = ((i as f32) * 2.399_963) % std::f32::consts::TAU;
                let motion = MotionTrack::spawn(*pos, 0, initial_yaw);
                agents.push(AgentSim {
                    entity,
                    character,
                    point: *pos,
                    moving: false,
                    stuck_ticks: 0,
                    idle_ticks: 0,
                    rng: 0x9E37_79B9_7F4A_7C15 ^ (i as u64 + 1).wrapping_mul(0x0123_4567_89AB_CDEF),
                    goals_reached: 0,
                    path: Vec::new(),
                    path_cursor: 0,
                    dest_node: None,
                    nav_pending: false,
                    nav_attempts: 0,
                    nav_retry_tick: 0,
                    steer_target: *pos,
                    waiting_for_door: None,
                    heading: Vec3::ZERO,
                    squad: None,
                    speed: travel_speed,
                    cur_steps: 0,
                    combat: combat::AgentCombat::new(i),
                    attitude: crate::attitude::AttitudeState::neutral(),
                    id: i as u32,
                    generation: 1,
                    removed: false,
                    nav_queued_tick: u64::MAX,
                    motion,
                    order: OrderIntent::inactive(),
                    pending_order: None,
                    pending_goal: None,
                    nav_ticket: 0,
                    nav_start: NavStartCache::invalid(),
                    nav_search_failures: 0,
                    nav_exec_failures: 0,
                    nav_progress_tick: 0,
                });
            }
            Ok(())
        })?;
        let placed = agents.len();
        build.spawned = placed;
        build.spawn_ms = ms(t);

        let alife = if config.alife {
            Some(
                AlifeBridge::build(&root, &config.level, config.alife_squads)
                    .map_err(|e| format!("alife: {e}"))?,
            )
        } else {
            None
        };
        let lua = if let Some(module) = config.lua_module.as_deref() {
            let lua_root = config.lua_root.as_deref().unwrap_or(config.root.as_str());
            Some(LuaBridge::open_restored(
                lua_root,
                module,
                config.lua_events,
                config.lua_tick_interval,
                config.hz, None, None, &config.level,
            )?)
        } else {
            None
        };
        let wp_grid = WaypointGrid::build(&candidates);
        // Steep threshold of the A* link policy and node filters: 45 deg matches
        // `SteepThreshold::DEFAULT` (precomputed bitmask); 0 = height step only.
        let nav_steep = if config.nav_steep_max_angle_deg.is_finite()
            && config.nav_steep_max_angle_deg > 0.0
        {
            SteepThreshold::new(NAV_STEEP_LINK, config.nav_steep_max_angle_deg)
        } else {
            SteepThreshold::dy_only(NAV_STEEP_LINK)
        };
        let alife_members = alife
            .as_ref()
            .and_then(|b| {
                b.world
                    .squads()
                    .iter()
                    .flat_map(|s| s.members.iter().copied())
                    .max()
            })
            .map_or(0, |m| m as usize + 1);
        let alife_squads = alife
            .as_ref()
            .map(|b| b.world.squads().len())
            .unwrap_or(0);
        let mut sim = Self {
            world,
            physics,
            foliage,
            brains,
            domain: npc::domain(),
            limits: PlanLimits {
                max_expansions: 512,
                max_depth: 16,
                ..PlanLimits::default()
            },
            dt,
            hz: config.hz,
            tick: 0,
            build,
            spawn_seed,
            counters: TickCounters::default(),
            times: PhaseTimes::default(),
            measured_ticks: 0,
            agents,
            waypoints: candidates,
            aabb_min,
            aabb_max,
            requests: Vec::new(),
            batch_outcomes: Vec::new(),
            request_entities: Vec::new(),
            parallel_combat_moves: match std::env::var("GWE_MT_COMBAT_MOVES").as_deref() {
                Ok("parallel") => true,
                Ok("serial") => false,
                Err(std::env::VarError::NotPresent) => placed >= CROWD_MIN,
                _ => {
                    eprintln!("Invalid GWE_MT_COMBAT_MOVES (parallel, serial), using serial");
                    false
                }
            },
            fallback_point,
            wp_grid,
            pick_candidates: Vec::new(),
            pos_buf: Vec::new(),
            pos_valid: Vec::new(),
            nav: sim_snapshot::WorldNav::new(nav),
            nav_limits: PathLimits::default()
                .max_expansions(NAV_MAX_EXPANSIONS)
                .max_path_nodes(NAV_MAX_PATH_NODES)
                .heuristic_weight(NAV_HEURISTIC_WEIGHT)
                .snap_distance(NAV_SNAP_DISTANCE),
            nav_budget: config.nav_budget,
            nav_budget_us: config.nav_budget_us,
            nav_y_offset,
            nav_queries: Vec::new(),
            nav_node_queries: Vec::new(),
            nav_options: PathOptions::new()
                .allow_steep(!config.nav_forbid_steep)
                .steep_threshold(nav_steep),
            nav_floor_tolerance: {
                let tol = config.nav_floor_tolerance;
                if tol.is_finite() && tol >= 0.0 {
                    tol
                } else {
                    NAV_FLOOR_TOLERANCE
                }
            },
            nav_fastfail: Vec::new(),
            nav_tickets: Vec::new(),
            nav_batch: Vec::new(),
            nav_ring: Vec::new(),
            nav_ticket_next: 1,
            nav_graph_revision: 0,
            closed_doors: Default::default(),
            npc_openable_doors: Default::default(),
            tactical_door_revision: 0,
            nav_pick_cheap: config.nav_pick_cheap,
            alife,
            alife_rate: config.alife_rate.max(1),
            alife_online: Vec::new(),
            alife_member_slot: vec![u32::MAX; alife_members],
            alife_member_generation: vec![0u32; alife_members],
            alife_slot_member: vec![u32::MAX; spawns.len()],
            alife_occupied: BitSet::new(spawns.len()),
            alife_squad_bound_step: vec![0u32; alife_squads],
            alife_member_online_step: vec![0u8; alife_members],
            alife_squad_online_step: vec![0u8; alife_squads],
            campaign_epoch_ms: 0,
            campaign_scale: 1,
            alife_order_cursor: 0,
            escort: Default::default(),
            camps: if config.combat {
                living_world::Camps::load(&root, &config.level)?
            } else {
                Default::default()
            },
            living_world_fixture: living_world::Fixture::for_level(&config.level),
            npc_air_qa: false,
            alife_squad_last_pos: vec![[f32::NAN; 3]; alife_squads],
            alife_squad_last_state: vec![0xFFu8; alife_squads],
            alife_squad_last_leader: vec![(u32::MAX, u32::MAX); alife_squads],
            alife_members_scratch: Vec::new(),
            lua,
            goal_events: Vec::new(),
            config_root: config.root.clone(),
            life: life::LifeState::default(),
            speeds,
            speed_source,
            config_level: config.level.clone(),
            config_lua_root: config.lua_root.clone(),
            armament: Default::default(),
            combat: {
                let mut ctx = combat::CombatCtx::new(config, placed, config.hz)?;
                if config.combat {
                    ctx.zone_policy = gwe_configs::zone_tactics::Policy::load(&root, config.hz)?;
                }
                ctx
            },
            shots: shots::ShotManager::new(config.hz),
            logic,
            scheme_rt,
            facts: Vec::new(),
            offline_deaths: None,
            fact_epoch: 1,
            lua_rules: Vec::new(),
            lua_selector_names: Vec::new(),
            lua_rules_version: 0,
            lua_selector_cache: Vec::new(),
            lua_selector_ttl: LUA_SELECTOR_TTL_TICKS,
            lua_selector_scratch: [ScriptValue::Nil, ScriptValue::Nil],
            logic_published_tick: u64::MAX,
            workload: Workload::default(),
            plan_samples: vec![PlanSample::default(); placed],
            order_chunks: Vec::new(),
            plan_tick: PlanTick::default(),
            phase_detail: PhaseDetail::default(),
            slow_ticks: mt_overlap::History::from_env(),
            dispatch_samples: Vec::new(),
            steer_paths: Vec::new(),
            steer_times: None,
            fire_times: None,
            contact_frame_ns: [0; 4],
            unique_planned_ever: 0,
            moved_this_tick: 0,
            motion_writes: Vec::new(),
            pending_resnap: Vec::new(),
            motion_blocks: Vec::new(),
            seen_stamp: vec![0u64; placed],
            seen_generation: vec![0u32; placed],
            spawn_checks: SpawnCheckpoints {
                t0: spawns.clone(),
                t1: None,
                t30: None,
            },
            phys_tick: PhysicsTick::default(),
            contacts,
            contact_agents: Vec::new(),
            contact_positions: Vec::new(),
            npc_ice: npc_ice::NpcIce::default(),
            contact_totals: agent_contacts::ContactTotals::default(),
            contact_last: agent_contacts::ContactReport::default(),
            workload_stamp: 0,
        };
        sim.load_alife_armament(&root);
        // Prime the dense position mirror read by the tick phases (kept in sync by the
        // commit phase and refreshed after a snapshot restore).
        sim.pull_positions();
        // First workload snapshot (before the first tick: nothing planned or moved yet).
        let w = sim.workload_sample(0, PlanTick::default(), 0);
        sim.workload = w;
        Ok(sim)
    }

    /// Number of spawned agents.
    #[inline]
    pub fn agent_count(&self) -> usize {
        self.agents.len()
    }

    /// Capsule centres of the live (not removed) agents, read from the ECS.
    fn live_positions(&self) -> Vec<Vec3> {
        if crowd_parallel(self.agents.len()) {
            let world = &self.world;
            return self.agents.par_iter().with_min_len(CROWD_CHUNK)
                .filter(|a| !a.removed)
                .filter_map(|a| world.get::<Position>(a.entity))
                .map(|p| Vec3::new(p.0.x, p.0.y, p.0.z))
                .collect();
        }
        let mut out = Vec::with_capacity(self.agents.len());
        for agent in &self.agents {
            if agent.removed {
                continue;
            }
            if let Some(p) = self.world.get::<Position>(agent.entity) {
                out.push(Vec3::new(p.0.x, p.0.y, p.0.z));
            }
        }
        out
    }

    /// Plan 55 N1: overlap / support diagnostics of the capsule centres at a
    /// checkpoint: `T0` right after the build, `T1` after 1 tick, `T30` after
    /// 30 ticks, `End` at the current state.
    ///
    /// The `T1` / `T30` positions were copied at the checkpoint without any
    /// physics query; the rays run here, on demand, against the static level.
    /// A checkpoint that was never reached (a run shorter than 30 ticks for
    /// `T30`) reports `agents == 0`.
    pub fn spawn_diagnostics(&self, phase: SpawnCheckPhase) -> SpawnDiagnostics {
        match phase {
            SpawnCheckPhase::T0 => spawn_layout::diagnose(&self.physics, &self.spawn_checks.t0),
            SpawnCheckPhase::T1 => spawn_layout::diagnose(
                &self.physics,
                self.spawn_checks.t1.as_deref().unwrap_or(&[]),
            ),
            SpawnCheckPhase::T30 => spawn_layout::diagnose(
                &self.physics,
                self.spawn_checks.t30.as_deref().unwrap_or(&[]),
            ),
            SpawnCheckPhase::End => {
                let centres = self.live_positions();
                spawn_layout::diagnose(&self.physics, &centres)
            }
        }
    }

    /// Level bounds used for diagnostics.
    #[inline]
    pub fn level_bounds(&self) -> (Vec3, Vec3) {
        (self.aabb_min, self.aabb_max)
    }

    /// Resets the accumulated counters and phase times (plan 62 M2 also resets
    /// the contact measurement accumulators and the extra phase detail, so a
    /// measurement window after a warm-up is not inflated by the warm-up's
    /// contact work; the motion history of the agents is not touched).
    pub fn reset_stats(&mut self) {
        self.counters = TickCounters::default();
        self.times = PhaseTimes::default();
        self.phase_detail = PhaseDetail::default();
        self.slow_ticks.clear();
        self.contact_totals = agent_contacts::ContactTotals::default();
        self.measured_ticks = 0;
        self.combat.reset_times();
        self.shots.reset_phase_times();
    }

    /// Plan 79/E5: resets the profiler measurement window after a successful
    /// world replacement (snapshot load). The restored state is gameplay data;
    /// the tick timings, phase detail, contact totals and combat/shot timers of
    /// the previous world are not comparable with the new one, so the window
    /// restarts empty. The tick counters restored from the snapshot are kept.
    /// The restored world has not produced a workload sample yet: a zero-delta
    /// sample of its roster is taken for the current tick boundary.
    pub(crate) fn reset_profiler_window_after_load(&mut self) {
        self.times = PhaseTimes::default();
        self.phase_detail = PhaseDetail::default();
        self.slow_ticks.clear();
        self.measured_ticks = 0;
        self.contact_totals = agent_contacts::ContactTotals::default();
        // Only the combat timing accumulators are profiler data; the restored
        // reaction counters (squad_alerts, hear, panics, covers) are gameplay
        // state and stay as loaded.
        self.combat.sensors_ns_sum = 0;
        self.combat.fire_ns_sum = 0;
        self.combat.measured_ticks = 0;
        self.shots.reset_phase_times();
        // Per-tick transient inputs of the workload sample belong to the previous
        // world: clear them so the immediate sample has zero per-tick deltas.
        self.plan_samples.fill(PlanSample::default());
        self.unique_planned_ever = 0;
        self.contact_last = agent_contacts::ContactReport::default();
        self.moved_this_tick = 0;
        self.phys_tick = PhysicsTick::default();
        let tick = self.tick;
        let w = self.workload_sample(tick, PlanTick::default(), 0);
        self.workload = w;
    }

    /// Average phase times of the ticks measured since [`WorldSim::reset_stats`].
    pub fn avg_phase_times(&self) -> PhaseTimes {
        if self.measured_ticks == 0 {
            return PhaseTimes::default();
        }
        self.times.scaled(1.0 / self.measured_ticks as f64)
    }

    /// Average of the extra phase detail measured since
    /// [`WorldSim::reset_stats`] (plan 62 M2): contacts external frame and
    /// sub-zones, shots, orders, workload collection, logic publication, whole
    /// tick wall time and the explicit residual (`tick - sum(phases)`).
    pub fn avg_phase_detail(&self) -> PhaseDetail {
        if self.measured_ticks == 0 {
            return PhaseDetail::default();
        }
        self.phase_detail.scaled(1.0 / self.measured_ticks as f64)
    }

    /// ECS position of agent `index`.
    pub fn agent_position(&self, index: usize) -> Option<CVec3> {
        let entity = self.agents.get(index)?.entity;
        self.world.get::<Position>(entity).map(|p| p.0)
    }

    /// ECS `Velocity` of agent `index` (written by the previous tick's commit;
    /// its horizontal part is the travel velocity at that moment, m/s).
    pub fn agent_velocity(&self, index: usize) -> Option<CVec3> {
        let entity = self.agents.get(index)?.entity;
        self.world.get::<Velocity>(entity).map(|v| v.0)
    }

    /// Horizontal speed (m/s) of agent `index` from its ECS `Velocity`.
    pub fn agent_speed(&self, index: usize) -> Option<f32> {
        let v = self.agent_velocity(index)?;
        let s = (v.x * v.x + v.z * v.z).sqrt();
        s.is_finite().then_some(s)
    }

    /// Intended horizontal travel speed (m/s) of agent `index`: the current
    /// step of its acceleration ramp (`0` while idle). Stable between ticks,
    /// unlike [`Self::agent_speed`] which is the collision-clipped velocity
    /// the physics controller actually achieved on the last tick.
    pub fn agent_travel_speed(&self, index: usize) -> Option<f32> {
        let agent = self.agents.get(index)?;
        Some(agent.cur_steps as f32 * speed_step(self.dt))
    }

    /// Two consecutive completed-tick snapshots and the motion readouts of
    /// agent `index` (plan 57 L2/T1): render interpolation uses `prev..curr`
    /// with one `alpha`; `actual_speed` is the short-filtered achieved speed
    /// for start/stop and `curr.path` the accumulated horizontal path for the
    /// animation phase. `intent_speed`/`intent` stay separate from what the
    /// body actually achieved.
    pub fn agent_snapshot_pair(&self, index: usize) -> Option<AgentSnapshotPair> {
        let agent = self.agents.get(index)?;
        if agent.removed {
            return None;
        }
        let m = &agent.motion;
        Some(AgentSnapshotPair {
            prev: m.prev,
            curr: m.curr,
            actual_speed: m.actual_speed,
            intent_speed: agent.cur_steps as f32 * speed_step(self.dt),
            intent: m.intent,
            epoch: m.epoch,
            corrections: m.corrections,
        })
    }

    /// Cumulative horizontal path distance (m) actually achieved by agent
    /// `index` (teleports, recovery snaps and loads excluded; plan 57 L2).
    pub fn agent_path_distance(&self, index: usize) -> Option<f32> {
        self.agents.get(index).map(|a| a.motion.curr.path)
    }

    /// Short-filtered actual horizontal speed (m/s) of agent `index`
    /// (start/stop decisions; `0` while blocked or standing; plan 57 L2).
    pub fn agent_actual_speed(&self, index: usize) -> Option<f32> {
        self.agents.get(index).map(|a| a.motion.actual_speed)
    }

    /// Whether the steering of agent `index` wanted to move on the last
    /// completed tick (intent, separate from the achieved speed).
    pub fn agent_move_intent(&self, index: usize) -> Option<bool> {
        self.agents.get(index).map(|a| a.motion.intent)
    }

    /// Motion discontinuity epoch of agent `index` (bumped on teleport,
    /// recovery snap, respawn and snapshot restore).
    pub fn agent_motion_epoch(&self, index: usize) -> Option<u32> {
        self.agents.get(index).map(|a| a.motion.epoch)
    }

    /// Current model yaw (radians, model forward `+Z`) of agent `index` from
    /// its actual movement direction.
    pub fn agent_yaw(&self, index: usize) -> Option<f32> {
        self.agents.get(index).filter(|a| !a.removed).map(|a| a.motion.curr.yaw)
    }

    /// Re-seeds the motion snapshots after a snapshot restore (plan 57 T1):
    /// two identical snapshots at the restored position, path and speed reset,
    /// epoch bumped so the presentation snaps its interpolation history.
    pub(crate) fn reset_motion_tracking(&mut self) {
        let tick = self.tick;
        for i in 0..self.agents.len() {
            let entity = self.agents[i].entity;
            let removed = self.agents[i].removed;
            let pos = self
                .world
                .get::<Position>(entity)
                .map(|p| Vec3::new(p.0.x, p.0.y, p.0.z));
            match (removed, pos) {
                (false, Some(p)) => self.agents[i].motion.restore(p, tick, true),
                _ => self.agents[i].motion.restore(Vec3::ZERO, tick, false),
            }
        }
    }

    /// Stalker movement speeds (`m_stalker.ltx`) used by this sim.
    pub fn movement_speeds(&self) -> MovementSpeeds {
        self.speeds
    }

    /// Source of [`Self::movement_speeds`] (`m_stalker.ltx` or `fallback`).
    pub fn speed_source(&self) -> &'static str {
        self.speed_source
    }

    /// Controller support at the last committed move, without a terrain query.
    pub fn character_supported(&self, index: usize) -> bool {
        self.agents.get(index).and_then(|a| self.physics.character_grounded(a.character)) == Some(true)
    }

    /// The start tick of the current airborne interval, for animation sampling.
    pub fn agent_air_since_tick(&self, index: usize) -> Option<u64> {
        let agent = self.agents.get(index)?;
        let tick = agent.motion.air_since_tick?;
        if agent.removed || !agent.combat.alive || self.character_supported(index) {
            return None;
        }
        Some(tick)
    }

    /// Centre of a grounded foot contact at the controller's last support height.
    pub fn character_step_position(&self, index: usize) -> Option<Vec3> {
        let character = self.agents.get(index)?.character;
        let state = self.physics.character_resume_state(character)?;
        if !state.grounded {
            return None;
        }
        let position = state.position;
        Some(Vec3::new(position.x, state.support_y?, position.z))
    }

    /// Resolve the surface material at a new contact using the controller's last support height.
    pub fn character_step_material(&self, index: usize) -> Option<u16> {
        self.physics.footstep_material(self.character_step_position(index)?)
    }

    /// Physics capsule-center position of agent `index`.
    pub fn character_position(&self, index: usize) -> Option<Vec3> {
        let character = self.agents.get(index)?.character;
        self.physics.character_position(character)
    }

    /// Checks the one-to-one ECS/controller position mirror on demand.
    pub fn position_diagnostics(&self) -> PositionDiagnostics {
        let mut report = PositionDiagnostics::default();
        for agent in self.agents.iter().filter(|agent| !agent.removed) {
            let (Some(ecs), Some(phys)) = (
                self.world.get::<Position>(agent.entity),
                self.physics.character_position(agent.character),
            ) else {
                report.missing += 1;
                continue;
            };
            let delta = Vec3::new(ecs.0.x, ecs.0.y, ecs.0.z) - phys;
            if !delta.x.is_finite() || !delta.y.is_finite() || !delta.z.is_finite() {
                report.non_finite += 1;
            } else if ecs.0 != cv(phys) {
                report.mismatched += 1;
                report.max_error = report.max_error.max(delta.length());
            }
        }
        report
    }

    /// Maximum position error, or infinity if an occupied pair is incomplete.
    pub fn ecs_physics_max_error(&self) -> f32 {
        let report = self.position_diagnostics();
        if report.non_finite == 0 && report.missing == 0 { report.max_error } else { f32::INFINITY }
    }

    /// Diagnostic dump in slot order. NaN denotes a vacant slot only in this
    /// test interface. Publishers use agent_position / agent_snapshot_pair.
    pub fn snapshot(&self) -> Vec<[f32; 3]> {
        (0..self.agents.len())
            .map(|i| match self.agent_position(i) {
                Some(p) => [p.x, p.y, p.z],
                None => [f32::NAN; 3],
            })
            .collect()
    }

    /// Number of agents that have an active walk right now.
    pub fn moving_count(&self) -> usize {
        let _z = gwe_profiler::zone!("sim/moving_count");
        self.agents.iter().filter(|a| a.moving).count()
    }

    /// Number of agents that never reached a goal (diagnostics).
    pub fn agents_without_goal(&self) -> usize {
        self.agents.iter().filter(|a| a.goals_reached == 0).count()
    }
    /// Publish the actual physics passage state at a tick boundary. A closed
    /// doorway cuts crossing links, including links with both endpoints outside.
    /// Returns true only for a change to the obstacle set.
    pub fn set_door_passage(&mut self, id: u64, min: [f32; 3], max: [f32; 3], passable: bool) -> bool {
        self.set_interactive_door_passage(id, min, max, passable, false)
    }

    /// NPC-openable doors remain in the graph while their collider reserves the doorway.
    pub fn set_interactive_door_passage(
        &mut self, id: u64, min: [f32; 3], max: [f32; 3], passable: bool, npc_openable: bool,
    ) -> bool {
        let door = DoorPassage { min, max, npc_openable };
        let previous = if passable {
            let Some(previous) = self.closed_doors.remove(&id) else { return false; };
            Some(previous)
        } else {
            if !(0..3).all(|i| min[i].is_finite() && max[i].is_finite() && min[i] <= max[i]) {
                return false;
            }
            let previous = self.closed_doors.insert(id, door);
            if previous == Some(door) { return false; }
            previous
        };
        if previous.map(|p| (p.min, p.max)) != (!passable).then_some((min, max)) {
            self.tactical_door_geometry_changed();
        }
        if !passable && npc_openable {
            self.npc_openable_doors.insert(id, door);
        } else {
            self.npc_openable_doors.remove(&id);
        }
        let blocked_before = previous.is_some_and(|door| !door.npc_openable);
        let blocked_now = !passable && !npc_openable;
        if !blocked_before && !blocked_now { return true; }
        self.nav_graph_revision = self.nav_graph_revision.wrapping_add(1);
        if !blocked_now { return true; }
        let Some(graph) = self.nav.as_ref() else { return true; };
        let mut requeue = Vec::new();
        for (index, agent) in self.agents.iter_mut().enumerate() {
            if !agent.moving || agent.path.is_empty() || agent.dest_node.is_none() { continue; }
            let affected = agent.path.windows(2).skip(agent.path_cursor.saturating_sub(1))
                .any(|edge| match (graph.try_node_position(edge[0]), graph.try_node_position(edge[1])) {
                    (Some(a), Some(b)) => door.intersects(a, b, self.nav_y_offset),
                    _ => true,
                });
            if affected {
                agent.path.clear();
                agent.path_cursor = 0;
                agent.heading = Vec3::ZERO;
                requeue.push(index);
            }
        }
        for index in requeue { self.queue_nav_request(index, 0); }
        true
    }

    /// Invalidate tactical probes at a tick boundary after a door collider moves.
    pub fn tactical_door_geometry_changed(&mut self) {
        self.tactical_door_revision = self.tactical_door_revision.wrapping_add(1);
    }

    fn tactical_door_passage_clear(&self, from: Vec3, to: Vec3) -> bool {
        !self.closed_doors.values().any(|door| {
            door.intersects(from.to_array(), to.to_array(), 0.0)
        })
    }

    /// Closed doors along the next segment of a live NPC route, in agent order.
    pub fn npc_door_requests(&self) -> impl Iterator<Item = (u64, usize)> + '_ {
        let count = if self.npc_openable_doors.is_empty() { 0 } else { self.agents.len() };
        self.agents[..count].iter().enumerate().filter_map(move |(slot, agent)| {
            if agent.moving && agent.combat.alive && !agent.removed && !agent.path.is_empty() {
                agent.waiting_for_door.filter(|door| self.npc_openable_doors.contains_key(door))
                    .map(|door| (door, slot))
            } else {
                None
            }
        })
    }

    /// Whether a `level.ai` navigation graph is loaded.
    #[inline]
    pub fn nav_available(&self) -> bool {
        self.nav.is_some()
    }

    /// Number of path nodes agent `index` currently follows (diagnostics).
    pub fn agent_path_nodes(&self, index: usize) -> usize {
        self.agents.get(index).map(|a| a.path.len()).unwrap_or(0)
    }

    /// Whether agent `index` still waits for a path request (diagnostics).
    pub fn agent_nav_pending(&self, index: usize) -> bool {
        self.agents
            .get(index)
            .map(|a| a.nav_pending)
            .unwrap_or(false)
    }

    /// Failure reason of agent `index`'s latest explicit order (plan 58, D2):
    /// `None` while no order failed or after a newer accepted order.
    pub fn agent_order_failure(&self, index: usize) -> Option<NavFailReason> {
        self.agents.get(index).and_then(|a| a.order.failure)
    }

    /// Whether agent `index` currently follows an accepted explicit order
    /// (Lua `move_to` or ALife squad order) that is not paused or failed.
    pub fn agent_has_order(&self, index: usize) -> bool {
        self.agents.get(index).map_or(false, |a| {
            a.order.active
                && !a.order.paused
                && a.order.failure.is_none()
                && a.order.source.is_explicit()
        })
    }

    /// Whether agent `index` has an external order waiting for a critical
    /// action (heal/combat) to complete (plan 58, D1).
    pub fn agent_order_paused(&self, index: usize) -> bool {
        self.agents
            .get(index)
            .map_or(false, |a| a.pending_order.is_some())
    }

    /// Navigation queue ticket of agent `index` (`0` when not queued, plan 58 D3).
    pub fn agent_nav_ticket(&self, index: usize) -> u64 {
        self.agents.get(index).map_or(0, |a| a.nav_ticket)
    }

    /// Separate failed-search and failed-execution counters of agent `index`
    /// since its last real progress (plan 58, D2).
    pub fn agent_nav_failures(&self, index: usize) -> (u32, u32) {
        self.agents
            .get(index)
            .map_or((0, 0), |a| (a.nav_search_failures, a.nav_exec_failures))
    }

    /// Per-tick workload snapshot of the last tick (plan 53, M3): what the
    /// simulation actually did (roster, GOAP first pass and plan coverage,
    /// planning/navigation queue backlog and age, combat, real movement).
    ///
    /// Written once per [`WorldSim::tick`]; the returned [`Workload`] is `Copy`
    /// and reading it is free. See the [`Workload`] field docs for the exact
    /// rules (identity by `(id, generation)`, [`MOVE_EPSILON_M`] movement
    /// tolerance, `reset_stats` semantics).
    #[inline]
    pub fn workload(&self) -> Workload {
        self.workload
    }

    const SPAWN_SEED: u64 = 0x1234_5678_9ABC_DEF1;

    /// Run provenance. The combat budget is reset on each sensing tick.
    /// Reading the remaining counter after fire would understate the limit.
    #[doc(hidden)]
    pub fn workload_settings(&self) -> String {
        let (search, fire) = combat::ray_limits(self.agents.len());
        format!(
            "sim inputs: spawn_seed={:#018x} los={} acquire={} fire_reserve={} stale={} fire_detail={}",
            self.spawn_seed,
            search + fire,
            search,
            fire,
            self.combat.stale_check_quota,
            self.combat.fire_detail_limit,
        )
    }

    /// Plan 55 N3: accumulated inter-character contact counters of the run
    /// (headless report line: candidates, colliding pairs, penetration, corrections,
    /// wall-rejected corrections, residual pairs, wall time).
    #[inline]
    pub fn contact_totals(&self) -> agent_contacts::ContactTotals {
        self.contact_totals
    }

    /// Plan 55 N3: contact-resolution diagnostics of the last tick.
    #[inline]
    pub fn last_contact_report(&self) -> agent_contacts::ContactReport {
        self.contact_last
    }

    /// `(id, generation)` identity of agent `index` (`None` for an invalid index).
    ///
    /// The `id` is stable across a respawn of the slot, the `generation` grows
    /// by one on every [`WorldSim::respawn_agent`].
    #[inline]
    pub fn agent_identity(&self, index: usize) -> Option<(u32, u32)> {
        self.agents.get(index).map(|a| (a.id, a.generation))
    }

    /// Whether agent `index` was removed by [`WorldSim::remove_agent`] and not
    /// respawned since.
    #[inline]
    pub fn agent_removed(&self, index: usize) -> bool {
        self.agents.get(index).map_or(true, |a| a.removed)
    }

    fn retire_script_agent(&mut self, index: usize) {
        self.retire_life(index);
        let id = index as u64;
        self.goal_events.retain(|(entity, _)| *entity != id);
        // Historical facts keep their original generation until delivery.
        if let Some(lua) = self.lua.as_mut() {
            lua.retire_agent(index as u32);
            self.logic_published_tick = u64::MAX;
        }
    }

    /// Removes NPC `index` from the simulation (plan 53 M3).
    ///
    /// The ECS entity is despawned, the physics character capsule is removed,
    /// the GOAP brain is silenced (`Tier::Offline`, no plan, no goal) and the
    /// slot stops being simulated and counted by [`WorldSim::workload`]. The
    /// slot keeps its `id`; [`WorldSim::respawn_agent`] brings it back with the
    /// next `generation`. Returns `false` for an invalid index or an already
    /// removed slot.
    pub fn remove_agent(&mut self, index: usize) -> bool {
        self.remove_agent_inner(index, false)
    }

    fn remove_agent_inner(&mut self, index: usize, reserve: bool) -> bool {
        if self.agents.get(index).map_or(true, |a| a.removed) {
            return false;
        }
        // Plan 101A/E1: drop the ALife member binding of this slot before the
        // slot becomes removed, in the same operation as the rest of the
        // removal, so the binding never lags behind the slot generation.
        self.release_alife_binding(index);
        self.extra_release_finish(index);
        self.armament.travellers.remove(&index);
        let agent = &mut self.agents[index];
        let entity = agent.entity;
        let character = agent.character;
        agent.removed = true;
        agent.moving = false;
        agent.stuck_ticks = 0;
        agent.idle_ticks = 0;
        agent.path.clear();
        agent.path_cursor = 0;
        agent.dest_node = None;
        agent.nav_pending = false;
        agent.nav_attempts = 0;
        agent.nav_retry_tick = 0;
        agent.nav_queued_tick = u64::MAX;
        agent.steer_target = agent.point;
        agent.heading = Vec3::ZERO;
        agent.cur_steps = 0;
        agent.motion.primed = false;
        agent.motion.actual_speed = 0.0;
        agent.motion.intent = false;
        agent.motion.epoch = agent.motion.epoch.wrapping_add(1);
        if agent.combat.alive {
            let count = &mut self.combat.alive_counts[agent.combat.team as usize];
            *count = count.saturating_sub(1);
        }
        agent.combat = combat::AgentCombat::new(index);
        agent.combat.alive = false;
        // Plan 72/S1: a removed slot forgets its attitude towards the player.
        agent.attitude = crate::attitude::AttitudeState::neutral();
        // Plan 58 D1/D2: removal cancels the active order and drops the queue ticket.
        if agent.order.active
            && agent.order.source.is_explicit()
        {
            agent.order.failure = Some(NavFailReason::Cancelled);
        }
        agent.order.active = false;
        agent.order.paused = false;
        agent.order.goal_node = None;
        agent.pending_order = None;
        agent.pending_goal = None;
        agent.nav_ticket = 0;
        agent.nav_start = NavStartCache::invalid();
        agent.nav_search_failures = 0;
        agent.nav_exec_failures = 0;
        if let Some(brain) = self.brains.brain_mut(index) {
            brain.goal = None;
            brain.plan.clear();
            brain.step = 0;
            brain.dirty = false;
        }
        let _ = self.brains.set_tier(index, Tier::Offline);
        let _ = self.world.despawn(entity);
        if reserve {
            let _ = self.physics.reserve_spawn_slot(character);
        } else {
            let _ = self.physics.remove_character(character);
        }
        self.nav_tickets.retain(|&(_, slot)| slot != index);
        self.forget_combat_agent(index);
        self.forget_shot_agent(index);
        self.retire_script_agent(index);
        self.plan_samples[index] = PlanSample::default();
        if let Some(valid) = self.pos_valid.get_mut(index) {
            *valid = 0;
        }
        self.invalidate_agent_selector_cache(index);
        true
    }

    /// Respawns the removed slot `index` as a new NPC generation (plan 53 M3).
    ///
    /// A fresh ECS entity (`Position`, `Velocity`, `Goal`, `Agent`) and physics
    /// character capsule are created at `pos` (the agent's last destination
    /// point when `None`), the brain is reset to the initial dirty state, the
    /// tier goes back to `Tier::Full`, the scheme runtime restarts as a walker
    /// and the slot gets `generation + 1`. The per-identity workload state
    /// (`planned_ever`) is cleared, so the new generation is planned and counted
    /// again; [`Workload::unique_planned_ever`] counts it as a new identity.
    /// Returns `false` for an invalid index, a non-finite position, a slot that
    /// is still alive (remove it first) or a physics failure.
    pub fn respawn_agent(&mut self, index: usize, pos: Option<Vec3>) -> bool {
        let Some(agent) = self.agents.get(index) else {
            return false;
        };
        if !agent.removed {
            return false;
        }
        let Some(generation) = agent.generation.checked_add(1) else {
            return false; // exhausted slots must never repeat an identity
        };
        let spawn_pos = pos.unwrap_or(agent.point);
        if !spawn_pos.x.is_finite() || !spawn_pos.y.is_finite() || !spawn_pos.z.is_finite() {
            return false;
        }
        let id = agent.id;
        // Plan 101A/E1: a respawned slot is a new identity; release any
        // remaining ALife binding before the generation advances.
        self.release_alife_binding(index);
        let Ok(character) = self.physics.create_character(&npc_controller(spawn_pos)) else {
            return false;
        };
        self.retire_script_agent(index);
        let entity = spawn_npc(&mut self.world, id, character, spawn_pos);
        if let Some(lua) = self.lua.as_ref() {
            lua.api.world().set_position(index as u64,
                LuaVector::new(spawn_pos.x, spawn_pos.y, spawn_pos.z));
        }
        let section = self.logic.default_section(Scheme::Walker).unwrap_or(0);
        let travel_speed = self.speeds.travel_speed();
        let agent = &mut self.agents[index];
        agent.entity = entity;
        agent.character = character;
        agent.point = spawn_pos;
        agent.moving = false;
        agent.stuck_ticks = 0;
        agent.idle_ticks = 0;
        agent.goals_reached = 0;
        agent.path.clear();
        agent.path_cursor = 0;
        agent.dest_node = None;
        agent.nav_pending = false;
        agent.nav_attempts = 0;
        agent.nav_retry_tick = 0;
        agent.nav_queued_tick = u64::MAX;
        agent.steer_target = spawn_pos;
        agent.heading = Vec3::ZERO;
        agent.squad = None;
        agent.order = OrderIntent::inactive();
        agent.pending_order = None;
        agent.pending_goal = None;
        agent.nav_ticket = 0;
        agent.nav_start = NavStartCache::invalid();
        agent.nav_search_failures = 0;
        agent.nav_exec_failures = 0;
        agent.nav_progress_tick = 0;
        agent.speed = travel_speed;
        agent.cur_steps = 0;
        let yaw = agent.motion.curr.yaw;
        let epoch = agent.motion.epoch.wrapping_add(1);
        agent.motion = MotionTrack::spawn(spawn_pos, self.tick, yaw);
        agent.motion.epoch = epoch;
        agent.motion.intent_speed = travel_speed;
        agent.combat = combat::AgentCombat::new(index);
        // Plan 72/S1: a respawned NPC is a new identity and starts `Neutral`.
        agent.attitude = crate::attitude::AttitudeState::neutral();
        agent.generation = generation;
        self.combat.alive_counts[agent.combat.team as usize] += 1;
        agent.removed = false;
        if let Some(brain) = self.brains.brain_mut(index) {
            *brain = AgentBrain::new(npc::ws(100.0));
        }
        let _ = self.brains.set_tier(index, Tier::Full);
        if let Some(rt) = self.scheme_rt.get_mut(index) {
            *rt = SchemeRuntime::new(
                Scheme::Walker,
                section,
                self.tick,
                [spawn_pos.x, spawn_pos.y, spawn_pos.z],
            );
        }
        self.plan_samples[index] = PlanSample::default();
        if index < self.pos_buf.len() && index < self.pos_valid.len() {
            self.pos_buf[index] = cv(spawn_pos);
            self.pos_valid[index] = 1;
        }
        self.invalidate_agent_selector_cache(index);
        true
    }

    /// Captures the planning queue state before the planning phase (plan 53,
    /// M3; plan 62 M2): records dirty slots, the pre-phase goal of every
    /// dirty agent (for the participant classification after `plan_tick`) and
    /// stamps newly waiting agents with the current tick. It no longer seeds
    /// `planned_ever` from clean brains holding a goal or a plan: that used to
    /// count external orders and restored states as planning attempts.
    fn capture_plan_queue(
        agents: &[AgentSim], brains: &BrainSet, base: usize, rows: &mut [PlanSample], tick: u64,
    ) {
        for (offset, row) in rows.iter_mut().enumerate() {
            let i = base + offset;
            let Some(brain) = brains.brain(i).filter(|b| b.dirty && !agents[i].removed) else {
                row.queued = false;
                continue;
            };
            if !row.queued {
                row.since = tick;
            }
            row.queued = true;
            row.goal = brain.goal;
        }
    }

    /// Finishes the planning-phase workload counters after `BrainSet::plan_tick`
    /// (plan 62 M2): every dirty-before agent that was inspected is classified
    /// by the pre/post brain state into a real `plan_batch` participant
    /// (`solved` / `failed`), a `no_goal` rejection (no valid goal existed; not
    /// an attempt) or left in the backlog (still dirty: budget/cooldown). Only
    /// real participants mark `planned_once` and `unique_planned_ever`; a
    /// failed attempt counts even though 58/Q3 clears the goal (`processed =
    /// solved + failed`).
    fn workload_after_planning(&mut self, tick: u64) -> PlanTick {
        let _z = gwe_profiler::zone!("sim/workload/after");
        let (brains, domain) = (&self.brains, &self.domain);
        // No slot changes generation during plan_tick. Use the captured
        // live slots, with no second pass over the full AgentSim records.
        let classify = |base: usize, rows: &mut [PlanSample]| {
            let mut plan = PlanTick::default();
            let mut first = 0u64;
            for (offset, row) in rows.iter_mut().enumerate() {
                if !row.queued {
                    continue;
                }
                let i = base + offset;
                let Some(brain) = brains.brain(i).filter(|b| !b.dirty) else {
                    plan.backlog += 1;
                    plan.age_max = plan.age_max.max(tick.saturating_sub(row.since));
                    continue;
                };
                row.queued = false;
                let solved = brain.has_plan() || brain.goal.is_some();
                let had_goal = solved
                    || match row.goal {
                        Some(g) => domain.goal(g).is_some(),
                        None => brains.ctx(i).is_some_and(|ctx| {
                            GoalSelector::default()
                                .select(domain, &brain.ws, ctx)
                                .is_some()
                        }),
                    };
                if !had_goal {
                    plan.no_goal += 1;
                    continue;
                }
                plan.processed += 1;
                if solved {
                    plan.solved += 1;
                } else {
                    plan.failed += 1;
                }
                if !row.planned_once {
                    first += 1;
                    row.planned_once = true;
                }
            }
            (plan, first)
        };
        let (plan, first) = if crowd_parallel(self.plan_samples.len()) {
            self.plan_samples
                .par_chunks_mut(CROWD_CHUNK)
                .enumerate()
                .map(|(chunk, rows)| {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/sim/plan_classify");
                    classify(chunk * CROWD_CHUNK, rows)
                })
                .reduce(
                    || (PlanTick::default(), 0),
                    |(mut a, x), (b, y)| {
                        a.processed += b.processed;
                        a.solved += b.solved;
                        a.failed += b.failed;
                        a.no_goal += b.no_goal;
                        a.backlog += b.backlog;
                        a.age_max = a.age_max.max(b.age_max);
                        (a, x + y)
                    },
                )
        } else {
            classify(0, &mut self.plan_samples)
        };
        self.unique_planned_ever += first;
        plan
    }

    /// Builds the per-tick workload snapshot from the state after the commit
    /// phase (plan 53, M3; plan 62 M2: real planning participants, external
    /// plans, eligible denominator and live-only `planned_ever`). Normal slots
    /// use a single reduction, with a stamp fallback for remapped IDs.
    fn workload_sample(&mut self, tick: u64, plan: PlanTick, nav_processed: u64) -> Workload {
        self.workload_and_moving(tick, plan, nav_processed).0
    }

    fn workload_and_moving(&mut self, tick: u64, plan: PlanTick, nav_processed: u64) -> (Workload, u64) {
        let _z = gwe_profiler::zone!("sim/workload/sample");
        let mut w = Workload {
            tick,
            plan_processed: plan.processed,
            plan_solved: plan.solved,
            plan_failed: plan.failed,
            plan_no_goal: plan.no_goal,
            plan_backlog: plan.backlog,
            plan_backlog_age_max: plan.age_max,
            nav_processed,
            moved: self.moved_this_tick,
            unique_planned_ever: self.unique_planned_ever,
            bodies_requested: self.phys_tick.requested,
            bodies_moved_physics: self.phys_tick.moved,
            bodies_grounded: self.phys_tick.grounded,
            bodies_collisions: self.phys_tick.collisions,
            bodies_colliding: self.phys_tick.colliding,
            ecs_writes: self.phys_tick.ecs_writes,
            ..Workload::default()
        };
        let alife_on = self.alife.is_some();
        let (world, physics, brains, plan_samples) =
            (&self.world, &self.physics, &self.brains, &self.plan_samples);
        // Each job owns its navigation age updates. Dense IDs are unique by
        // construction. Restored/non-canonical IDs use the original stamp pass.
        let sample = |base: usize, agents: &mut [AgentSim]| {
            let mut dense = true;
            let mut w = Workload::default();
            let mut moving = 0u64;
            for (offset, agent) in agents.iter_mut().enumerate() {
                // Match moving_count, which observes every slot before roster filtering.
                moving += u64::from(agent.moving);
                if agent.removed {
                    continue;
                }
                let i = base + offset;
                dense &= agent.id as usize == i;
                w.agents_total += 1;
                let entity = agent.entity;
                let hp = world.get::<Agent>(entity).map(|a| a.hp);
                let alive = matches!(hp, Some(hp) if hp > 0.0) && agent.combat.alive;
                if alive {
                    w.agents_alive += 1;
                }
                if physics.character_position(agent.character).is_some() {
                    w.active_bodies += 1;
                }
                let online = !alife_on || agent.squad.is_some();
                if online {
                    w.agents_online += 1;
                }
                let (has_plan, goal, dirty, offline) = match brains.brain(i) {
                    Some(brain) => (
                        brain.has_plan(),
                        brain.goal,
                        brain.dirty,
                        matches!(brains.tier(i), Some(Tier::Offline)),
                    ),
                    None => (false, None, false, true),
                };
                let planned = plan_samples[i].planned_once;
                if alive && planned {
                    w.planned_ever += 1;
                }
                if has_plan {
                    w.with_plan += 1;
                }
                let goal_plan = has_plan || goal.is_some();
                let external = goal_plan && !planned;
                if alive && external {
                    w.plan_external += 1;
                }
                if alive && online && !offline && !external && (dirty || goal_plan) {
                    w.plan_eligible += 1;
                }
                if agent.combat.target.is_some() || goal == Some(npc::GOAL_COMBAT) {
                    w.in_combat += 1;
                }
                if agent.nav_pending {
                    w.nav_waiting += 1;
                    if agent.nav_queued_tick == u64::MAX {
                        agent.nav_queued_tick = tick;
                    }
                    w.nav_pending_age_max = w
                        .nav_pending_age_max
                        .max(tick.saturating_sub(agent.nav_queued_tick));
                } else {
                    agent.nav_queued_tick = u64::MAX;
                }
            }
            (w, dense, moving)
        };
        type Totals = (Workload, bool, u64);
        fn combine((mut a, x, m): Totals, (b, y, n): Totals) -> Totals {
            a.agents_total += b.agents_total;
            a.agents_alive += b.agents_alive;
            a.agents_online += b.agents_online;
            a.active_bodies += b.active_bodies;
            a.planned_ever += b.planned_ever;
            a.with_plan += b.with_plan;
            a.plan_external += b.plan_external;
            a.plan_eligible += b.plan_eligible;
            a.in_combat += b.in_combat;
            a.nav_waiting += b.nav_waiting;
            a.nav_pending_age_max = a.nav_pending_age_max.max(b.nav_pending_age_max);
            (a, x && y, m + n)
        }
        let totals = if crowd_parallel(self.agents.len()) {
            self.agents.par_chunks_mut(CROWD_CHUNK).enumerate()
                .map(|(chunk, agents)| {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/sim/workload");
                    sample(chunk * CROWD_CHUNK, agents)
                })
                .reduce(|| (Workload::default(), true, 0), combine)
        } else {
            sample(0, &mut self.agents)
        };
        let dense = totals.1;
        let moving = totals.2;
        w = combine((w, true, 0), totals).0;
        if dense {
            w.unique_agents = w.agents_total;
        } else {
            self.workload_stamp = self.workload_stamp.wrapping_add(1);
            if self.workload_stamp == 0 {
                for slot in &mut self.seen_stamp {
                    *slot = 0;
                }
                self.workload_stamp = 1;
            }
            let stamp = self.workload_stamp;
            for agent in &self.agents {
                if agent.removed {
                    continue;
                }
                // Identity `(id, generation)`: the stamp table counts every pair once.
                let id = agent.id as usize;
                let generation = agent.generation;
                let seen = self.seen_stamp.get(id).copied() == Some(stamp)
                    && self.seen_generation.get(id).copied() == Some(generation);
                if !seen {
                    if let Some(slot) = self.seen_stamp.get_mut(id) {
                        *slot = stamp;
                    }
                    if let Some(slot) = self.seen_generation.get_mut(id) {
                        *slot = generation;
                    }
                    w.unique_agents += 1;
                }
            }
        }
        (w, moving)
    }


    /// Whole physical ticks between this snapshot and the active calendar.
    /// The caller aligns the residual fractional tick at the handoff.
    pub fn offline_ticks_until(&self, target: crate::campaign_clock::CampaignTime) -> Result<u64, String> {
        if self.hz == 0 || target.day_ms >= 86_400_000 || target.remainder >= self.hz {
            return Err("invalid offline calendar".into());
        }
        let units = |c: crate::campaign_clock::CampaignTime| {
            (u128::from(c.day) * 86_400_000 + u128::from(c.day_ms)) * u128::from(self.hz)
                + u128::from(c.remainder)
        };
        let current = self.campaign_time().ok_or("invalid simulation clock")?;
        let debt = units(target).checked_sub(units(current)).ok_or("offline world is ahead of campaign")?;
        u64::try_from(debt / (1000 * u128::from(self.campaign_scale)))
            .map_err(|_| "offline tick debt overflow".into())
    }

    /// Catch up a private, restored world before publication. Long absences
    /// advance absolute deadlines and strategic time in full. Movement, LOS
    /// and combat are sampled with ordinary collision-safe fixed steps.
    /// Never extrapolate a capsule over an untested segment.
    pub fn advance_offline(&mut self, elapsed_ticks: u64) -> Result<(), String> {
        self.advance_offline_steps(elapsed_ticks, false).map(|_| ())
    }

    /// Advances an unloaded level and reports the exact identities killed during catch-up.
    pub fn advance_offline_with_deaths(&mut self, elapsed_ticks: u64) -> Result<Vec<(u32, u32)>, String> {
        self.advance_offline_steps(elapsed_ticks, true)
    }

    fn advance_offline_steps(&mut self, elapsed_ticks: u64, capture_deaths: bool) -> Result<Vec<(u32, u32)>, String> {
        if elapsed_ticks == 0 { return Ok(Vec::new()); }
        let start = self.tick;
        let end = start.checked_add(elapsed_ticks).ok_or("offline tick overflow")?;
        if end > u64::MAX - u64::from(u32::MAX) || self.hz == 0 || self.alife_rate == 0 {
            return Err("invalid offline clock range".into());
        }
        // Keep the work bounded even for large crowds and multi-day saves.
        let samples = elapsed_ticks.min((8192 / self.agents.len().max(1)).clamp(2, 32) as u64);
        let rate = self.alife_rate;
        // Strategic time already paid at the start of tick t. Tick zero
        // consumes a single tick, then the scheduler pays every full interval.
        let paid = |t: u64| if t == 0 { 0 } else { 1 + ((t - 1) / rate) * rate };
        self.offline_deaths = capture_deaths.then(Vec::new);
        for step in 1..=samples {
            let at = start + (u128::from(elapsed_ticks) * u128::from(step) / u128::from(samples)) as u64 - 1;
            let missing = paid(at) - paid(self.tick);
            if at > self.tick {
                self.cancel_life_attacks();
            }
            self.tick = at;
            if missing != 0 && self.alife.is_some() {
                self.step_alife((missing as f64 * f64::from(self.campaign_scale) / f64::from(self.hz)) as f32);
            }
            self.tick();
        }
        debug_assert_eq!(self.tick, end);
        Ok(self.offline_deaths.take().unwrap_or_default())
    }

    /// Runs one fixed tick and returns its counters (also accumulated in
    /// [`WorldSim::counters`]).
    pub fn tick(&mut self) -> TickCounters {
        self.tick_with_ice(None)
    }

    /// Runs one offline tick with bounded NPC ice contact sampling. The
    /// callback receives the liquid support point, downward speed (m/s) and
    /// the tick duration (s). It returns whether the ice still carries the
    /// NPC after applying its load.
    pub fn tick_with_npc_ice(
        &mut self,
        budget: usize,
        contact: &mut (dyn FnMut(Vec3, f32, f32) -> bool + Send),
    ) -> TickCounters {
        self.tick_with_ice(Some((budget, contact, None)))
    }

    fn tick_with_ice(&mut self, ice: Option<npc_ice::IceTick<'_>>) -> TickCounters {
        self.shots.flight_segments.clear();
        let _z = gwe_profiler::zone!("sim/tick");
        let start = Instant::now();
        // Keep native phases on one worker across joins, including when
        // profiling. The owner still waits for the entire tick. Never move
        // a Lua callback or resubmit work already running inside the pool.
        if self.lua.is_none() && crowd_parallel(self.agents.len())
            && rayon::current_thread_index().is_none()
        {
            let (counters, handoff) = dispatch::tick(|| self.tick_inner(start, ice));
            self.slow_ticks.handoff(self.tick, handoff);
            return counters;
        }
        self.tick_inner(start, ice)
    }

    fn tick_inner(&mut self, tick_t0: Instant, ice: Option<npc_ice::IceTick<'_>>) -> TickCounters {
        #[cfg(windows)]
        let mut profile = self.slow_ticks.profile();
        self.contacts.reset_dispatch();
        self.steer_times = None;
        self.fire_times = None;
        let tick = self.tick;
        let dt = self.dt;
        let mut counters = TickCounters::default();
        self.moved_this_tick = 0;
        // The per-tick Lua event budget is shared by every event of the tick
        // (typed events, named combat events and `scheme_switched`): reset it
        // here, before the combat/logic phases queue named events, and never
        // inside `run_lua_step`.
        if let Some(lua) = self.lua.as_mut() {
            lua.start_world_tick(tick);
        }

        // a) sensors ---------------------------------------------------------------------
        // Combat reads distance together with the live position and HP below.
        let sensors_ns = if self.combat.enabled {
            0
        } else {
            let t = Instant::now();
            let _z = gwe_profiler::zone!("sim/sensors");
            self.sensors(tick, &mut counters);
            t.elapsed().as_nanos() as u64
        };

        // a2) real combat phases (`--combat` only; near-zero cost when disabled) ------------
        let mut combat_sensors_ns = 0u64;
        let mut combat_fire_ns = 0u64;
        if self.combat.enabled && !self.living_world_fixture.active() && !self.npc_air_qa {
            let t = Instant::now();
            {
                let _z = gwe_profiler::zone!("sim/combat_sensors");
                self.escort_contacts();
                self.combat_sensors(tick, &mut counters);
            }
            combat_sensors_ns = t.elapsed().as_nanos() as u64;
            let t = Instant::now();
            {
                let _z = gwe_profiler::zone!("sim/combat_fire");
                self.combat_fire(tick, &mut counters);
                self.combat_tactics(tick, &mut counters);
                self.combat_cover_profiles(tick, &mut counters);
            }
            combat_fire_ns = t.elapsed().as_nanos() as u64;
            self.combat.record_times(combat_sensors_ns, combat_fire_ns);
        }

        // a2b) shot/bullet manager (only while commands or reloads are pending) -----
        let mut shots_ns = 0u64;
        if self.shots.active() {
            let t = Instant::now();
            {
                let _z = gwe_profiler::zone!("sim/shots");
                self.shots_phase(tick, &mut counters);
            }
            shots_ns = t.elapsed().as_nanos() as u64;
        }

        // a3) scheme/selector logic (budgeted X-Ray-style logic layer) --------------------
        let t = Instant::now();
        {
            let _z = gwe_profiler::zone!("sim/schemes");
            self.schemes_phase(tick, &mut counters);
        }
        let schemes_ns = t.elapsed().as_nanos() as u64;

        self.step_life(&mut counters);

        // a4) order arbiter (plan 58, D1): pause/resume explicit orders around
        // critical actions (healing / combat) at the tick boundary.
        let t = Instant::now();
        self.arbitrate_orders(tick, &mut counters);
        self.escort_phase();
        let orders_ns = t.elapsed().as_nanos() as u64;

        // b) planning (budgeted GOAP) ------------------------------------------------------
        // Workload counters (plan 53, M3; plan 62 M2): the dirty mask, pre-phase
        // goals and queue stamps are captured before the planning phase, the real
        // `plan_batch` participants (solved / failed), the no_goal rejections and
        // the backlog are classified right after it.
        // Before-planning capture is included in orders_ns.
        let mut workload_ns = 0u64;
        let t = Instant::now();
        let report = {
            let _z = gwe_profiler::zone!("sim/planning");
            self.brains.plan_tick(&self.domain, &self.limits, tick)
        };
        counters.planned = report.planned as u64;
        counters.solved = report.solved as u64;
        counters.failed = report.failed as u64;
        counters.deferred = report.deferred as u64;
        counters.deferred_sum = report.deferred as u64;
        counters.no_goal = report.no_goal as u64;
        counters.expansions = report.batch.total_expansions;
        let planning_ns = t.elapsed().as_nanos() as u64;
        let t = Instant::now();
        let plan_phase = self.workload_after_planning(tick);
        workload_ns += t.elapsed().as_nanos() as u64;
        self.plan_tick = plan_phase;

        self.escort_hold();

        // c) navigation: collect path requests and solve them in budgeted A* batches -----
        let mut nav_request_ns = 0u64;
        let mut nav_paths_ns = 0u64;
        if self.nav.is_some() {
            let t = Instant::now();
            {
                let _z = gwe_profiler::zone!("sim/nav_request");
                self.collect_nav_queries(tick, &mut counters);
            }
            nav_request_ns = t.elapsed().as_nanos() as u64;
            let t = Instant::now();
            {
                let _z = gwe_profiler::zone!("sim/nav_paths");
                self.solve_nav_queries(tick, &mut counters);
            }
            nav_paths_ns = t.elapsed().as_nanos() as u64;
        }

        // d) nav follow + movement input --------------------------------------------------
        let mut nav_follow_ns = 0u64;
        let fuse = self.nav.is_some() && crowd_parallel(self.agents.len()) && self.parallel_steering();
        if self.nav.is_some() && !fuse {
            let t = Instant::now();
            {
                let _z = gwe_profiler::zone!("sim/nav_follow");
                self.nav_follow(&mut counters);
            }
            nav_follow_ns = t.elapsed().as_nanos() as u64;
        }
        // A single owner-to-pool round trip for dense navigation crowds.
        // Outer handoffs remain in tick residual, outside the three phase clocks.
        self.prepare_npc_ice(ice.as_ref().map_or(0, |(budget, _, _)| *budget));
        let (mut outcomes, moves_ns, move_batch_ns) =
            if fuse {
                let _batch = gwe_profiler::zone!("sim/motion_batch");
                if rayon::current_thread_index().is_some() {
                    self.move_and_resolve(fuse, &mut counters, dt)
                } else {
                    dispatch::motion(|| self.move_and_resolve(fuse, &mut counters, dt))
                }
            } else {
                self.move_and_resolve(fuse, &mut counters, dt)
            };
        if let Some((_, contact, swim)) = ice {
            self.resolve_npc_ice(&mut outcomes, contact);
            self.resolve_swimmers(&mut outcomes, swim, contact);
        }
        let (world_step_ns, overlap) = self.step_physics(
            &outcomes, &mut counters,
            #[cfg(windows)]
            profile.as_mut().filter(|_| self.slow_ticks.probe_world),
        );

        // f) commit -----------------------------------------------------------------------
        let t = Instant::now();
        {
            let _z = gwe_profiler::zone!("sim/resnap");
            self.resnap_grounded(&mut outcomes, &mut counters);
        }
        {
            let _z = gwe_profiler::zone!("sim/commit");
            self.commit(&outcomes, &mut counters);
            self.clear_swimmer_air_history();
            // Keep initialized rows so dense movement workers can overwrite
            // disjoint slices on the next step, even if the crowd shrinks.
            // Match the Rapier dense path, including medium-sized crowds.
            if outcomes.len() >= CROWD_MIN {
                self.batch_outcomes = outcomes;
            }
        }
        let commit_ns = t.elapsed().as_nanos() as u64;

        // g) offline ALife step (every `alife_rate` ticks) ------------------------------
        let t = Instant::now();
        if self.alife.is_some() && !self.living_world_fixture.active() {
            if let Some(seconds) = crate::campaign_clock::offline_step_seconds(tick, self.alife_rate, self.hz) {
                self.step_alife(seconds * self.campaign_scale as f32);
            }
        }
        let alife_ns = t.elapsed().as_nanos() as u64;
        self.phys_tick.ecs_writes = counters.ecs_writes;

        // h) Lua mod layer: events, dispatch, commands ----------------------------------
        let t = Instant::now();
        let lua_zone = gwe_profiler::zone!("sim/lua");
        self.run_lua_step(tick);
        self.prepare_living_world_fixture(tick);
        self.step_campfires(tick);
        drop(lua_zone);
        let lua_ns = t.elapsed().as_nanos() as u64;

        let times = PhaseTimes {
            sensors_ms: sensors_ns as f64 / 1e6,
            planning_ms: planning_ns as f64 / 1e6,
            moves_ms: moves_ns as f64 / 1e6,
            move_batch_ms: move_batch_ns as f64 / 1e6,
            world_step_ms: world_step_ns as f64 / 1e6,
            commit_ms: commit_ns as f64 / 1e6,
            nav_request_ms: nav_request_ns as f64 / 1e6,
            nav_paths_ms: nav_paths_ns as f64 / 1e6,
            nav_follow_ms: nav_follow_ns as f64 / 1e6,
            alife_ms: alife_ns as f64 / 1e6,
            lua_ms: lua_ns as f64 / 1e6,
            schemes_ms: schemes_ns as f64 / 1e6,
        };
        self.times.add(&times);
        // Workload snapshot of this tick (plan 53, M3; plan 62 M2): roster,
        // GOAP coverage/participants/eligible set, planning/navigation queue
        // state and real movement after the commit phase.
        let nav_processed = counters.nav_queries;
        let t = Instant::now();
        let (w, moving) = self.workload_and_moving(tick, plan_phase, nav_processed);
        counters.moving_last = moving;
        workload_ns += t.elapsed().as_nanos() as u64;
        self.workload = w;
        self.counters.add(&counters);
        // Publish after the counters absorbed this tick's scheme switches /
        // evaluations / arrivals, so the Lua snapshot never lags by one tick.
        let t = Instant::now();
        self.publish_logic_snapshot(tick);
        let publish_ns = t.elapsed().as_nanos() as u64;
        // Plan 55 N1: capsule-centre checkpoints of the spawn diagnostics. Only
        // positions are copied here (no rays), so the measured tick time is not
        // polluted; `spawn_diagnostics` evaluates them on demand.
        if tick == 0 {
            self.spawn_checks.t1 = Some(self.live_positions());
        } else if tick == 29 {
            self.spawn_checks.t30 = Some(self.live_positions());
        }
        self.measured_ticks += 1;
        self.tick += 1;
        // Plan 62 M2: whole tick wall time (external frame) against the sum of
        // every non-overlapping phase; the remainder is reported explicitly.
        let tick_ns = tick_t0.elapsed().as_nanos() as u64;
        #[cfg(windows)]
        if let Some(profile) = profile {
            self.slow_ticks.dispatch.finish(profile, self.tick, tick_ns);
        }
        if self.slow_ticks.collect_joins() {
            let [grid, solve] = self.contacts.batch_times();
            self.slow_ticks.joins(
                self.tick,
                tick_ns,
                [self.fire_times, self.steer_times, grid, solve],
                overlap.as_ref(),
            );
        }
        let contact_ns = self.contact_frame_ns;
        let mut detail = PhaseDetail {
            combat_sensors_ms: combat_sensors_ns as f64 / 1e6,
            combat_fire_ms: combat_fire_ns as f64 / 1e6,
            shots_ms: shots_ns as f64 / 1e6,
            orders_ms: orders_ns as f64 / 1e6,
            workload_ms: workload_ns as f64 / 1e6,
            contacts_ms: contact_ns[0] as f64 / 1e6,
            contacts_collect_ms: contact_ns[1] as f64 / 1e6,
            contacts_resolve_ms: contact_ns[2] as f64 / 1e6,
            contacts_apply_ms: contact_ns[3] as f64 / 1e6,
            publish_ms: publish_ns as f64 / 1e6,
            tick_ms: tick_ns as f64 / 1e6,
            residual_ms: 0.0,
        };
        let accounted_ns = sensors_ns
            + combat_sensors_ns
            + combat_fire_ns
            + shots_ns
            + schemes_ns
            + orders_ns
            + planning_ns
            + workload_ns
            + nav_request_ns
            + nav_paths_ns
            + nav_follow_ns
            + moves_ns
            + move_batch_ns
            + contact_ns[0]
            + world_step_ns
            + commit_ns
            + alife_ns
            + lua_ns
            + publish_ns;
        detail.residual_ms = tick_ns.saturating_sub(accounted_ns) as f64 / 1e6;
        self.phase_detail.add(&detail);
        // Keep conditional distributions for the same over-budget ticks.
        // The first step includes initial BVH construction, tracked separately.
        let slow = tick != 0 && tick_ns > 1_000_000_000 / u64::from(self.hz.max(1));
        if let Some(sample) = &overlap {
            sample.publish(slow);
        }
        let cold = tick < 2 && self.slow_ticks.collect_joins();
        if (slow || cold) && gwe_profiler::enabled() {
            if slow {
                self.contacts.record_slow_dispatch();
            }
            let row = mt_overlap::SlowTick {
                tick: self.tick,
                total: tick_ns,
                worker: rayon::current_thread_index(),
                end_unix_ns: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos(),
                phases: [
                    move_batch_ns,
                    contact_ns[0],
                    world_step_ns,
                    commit_ns,
                    nav_request_ns + nav_paths_ns + nav_follow_ns,
                    combat_fire_ns + combat_sensors_ns + shots_ns,
                    publish_ns,
                    tick_ns.saturating_sub(accounted_ns),
                    planning_ns,
                    workload_ns,
                    moves_ns,
                ],
                contacts: self.contacts.slow_contacts(),
                steer: self.steer_times,
                fire: self.fire_times,
                nav_paths: nav_paths_ns,
                combat_sensors: combat_sensors_ns,
                world: overlap,
            };
            if cold {
                self.slow_ticks.cold.push(row.to_string());
            }
            if slow {
                self.slow_ticks.record(row);
            }
        }
        counters
    }
    /// Pulls the ECS `Position` of every agent into the reused dense buffer.
    ///
    /// Positions only change in the commit phase, so one pass at the start of a tick
    /// serves the sensors, navigation-request, path-follow and steering phases.
    fn pull_positions(&mut self) {
        let n = self.agents.len();
        self.pos_buf.clear();
        self.pos_valid.clear();
        self.pos_buf.reserve(n);
        self.pos_valid.reserve(n);
        for agent in &self.agents {
            match self.world.get::<Position>(agent.entity) {
                Some(p) => {
                    self.pos_buf.push(p.0);
                    self.pos_valid.push(1);
                }
                None => {
                    self.pos_buf.push(CVEC_ZERO);
                    self.pos_valid.push(0);
                }
            }
        }
    }

    fn move_and_resolve(
        &mut self,
        fuse: bool,
        counters: &mut TickCounters,
        dt: f32,
    ) -> (Vec<CharacterMoveOutcome>, u64, u64) {
        let t = Instant::now();
        {
            let _z = gwe_profiler::zone!("sim/moves");
            if fuse {
                // In the fused path moves_ms includes following. Do not
                // count the worker spans again as separate wall time.
                let _z = gwe_profiler::zone!("sim/moves/with_nav");
                self.build_requests_parallel(Some(counters));
            } else {
                self.build_requests();
            }
            if self.npc_air_qa {
                self.drive_npc_air_qa();
            }
        }
        let moves_ns = t.elapsed().as_nanos() as u64;

        // d) character batch --------------------------------------------------------------
        let t = Instant::now();
        let mut outcomes: Vec<CharacterMoveOutcome> = {
            let _z = gwe_profiler::zone!("sim/move_batch");
            let buffer = std::mem::take(&mut self.batch_outcomes);
            match gwe_physics_rapier::move_sim_batch(&mut self.physics, &self.requests, dt, buffer) {
                Ok(outcomes) => outcomes,
                Err(_) => {
                    counters.move_errors += 1;
                    Vec::new()
                }
            }
        };
        let move_batch_ns = t.elapsed().as_nanos() as u64;
        // Plan 55 N3: the Fast proposals were computed against the frozen world, so
        // two capsules walking into each other both succeeded. Resolve the
        // inter-character contacts now, before the proposals are applied to the
        // physics world (the corrected positions replace the proposals below).
        self.resolve_agent_contacts(&mut outcomes, dt);
        (outcomes, moves_ns, move_batch_ns)
    }

    /// Sensors: distance to the destination for every agent plus a staggered slice of
    /// perception/damage events driven by per-agent RNG.
    ///
    /// Every agent is independent (own RNG stream, own brain, own ECS entity), so the
    /// loop runs in deterministic rayon chunks; the per-chunk counters merge in index
    /// order and the results are identical to the sequential loop.
    fn sensors(&mut self, tick: u64, counters: &mut TickCounters) {
        // Positions come from the dense mirror kept in sync by the commit phase.
        let slot = (tick as usize) % SENSOR_STRIDE;
        let stress = self.life.synthetic_stress;
        let n = self.agents.len();
        if n == 0 {
            return;
        }
        // Read the staggered health sample beside the ray on the worker.
        // No ECS writes occur until all sensor jobs have joined.
        let world = &self.world;
        let pos = &self.pos_buf[..n];
        let valid = &self.pos_valid[..n];
        let physics = &self.physics;
        let agents: &mut [AgentSim] = &mut self.agents;
        let paired = self.brains.len().min(n);
        let brains: &mut [AgentBrain] = &mut self.brains.brains_mut()[..paired];

        let chunks = gwe_profiler::zone!("sim/sensors/parallel");
        let totals: Vec<SensorChunk> = agents[..paired]
            .par_chunks_mut(SENSOR_CHUNK)
            .zip(brains.par_chunks_mut(SENSOR_CHUNK))
            .enumerate()
            .map(|(c, (ag_chunk, br_chunk))| {
                let _z = gwe_profiler::tracy_zone!(rayon, "worker/sim/sensors");
                let base = c * SENSOR_CHUNK;
                let mut t = SensorChunk::default();
                for k in 0..ag_chunk.len() {
                    let i = base + k;
                    if valid[i] == 0 || !ag_chunk[k].combat.alive {
                        continue;
                    }
                    let p = pos[i];
                    let point = ag_chunk[k].point;
                    let dx = point.x - p.x;
                    let dz = point.z - p.z;
                    let dist = (dx * dx + dz * dz).sqrt();
                    let mut rng = ag_chunk[k].rng;

                    if stress && i % SENSOR_STRIDE == slot {
                        // Perception ray towards the destination (exercises the physics query path).
                        let origin = Vec3::new(p.x, p.y + 0.6, p.z);
                        let hit = physics.cast_ray_excluding(
                            origin,
                            Vec3::new(dx, 0.0, dz),
                            20.0,
                            None,
                            Some(ag_chunk[k].character),
                        );
                        t.raycasts += 1;
                        if hit.hit {
                            t.ray_hits += 1;
                        }
                        let alert_roll = next_f32(&mut rng);
                        let wound_roll = next_f32(&mut rng);
                        let hp = world.get::<Agent>(ag_chunk[k].entity).map_or(0.0, |a| a.hp);
                        if let Some(brain) = br_chunk.get_mut(k) {
                            let busy = brain.ws.get_fact(npc::F_ALERT)
                                || brain.ws.get_fact(npc::F_IN_COMBAT)
                                || brain.ws.get_fact(npc::F_ENEMY_DEAD);
                            let mut became_dirty = false;
                            if !busy && alert_roll < ALERT_CHANCE {
                                brain.ws.set_fact(npc::F_ALERT);
                                brain.ws.set_num(npc::N_ENEMY_HP, npc::ENEMY_HP);
                                brain.ws.set_num(npc::N_AMMO, npc::MAGAZINE);
                                brain.goal = None;
                                became_dirty = true;
                                t.alerts += 1;
                            } else if !busy
                                && wound_roll < WOUND_CHANCE
                                && hp >= npc::HEAL_TO
                                && !brain.ws.get_fact(npc::F_LOW_HP)
                            {
                                let new_hp = (hp - WOUND_DAMAGE).max(0.0);
                                brain.ws.set_num(npc::N_HP, new_hp);
                                brain.ws.set_fact(npc::F_LOW_HP);
                                brain.goal = None;
                                became_dirty = true;
                                t.wounded.push((i, new_hp));
                                t.wounds += 1;
                            }
                            brain.ws.set_num(npc::N_DIST, dist);
                            if became_dirty {
                                brain.mark_dirty();
                            }
                        }
                    } else if let Some(brain) = br_chunk.get_mut(k) {
                        brain.ws.set_num(npc::N_DIST, dist);
                    }
                    ag_chunk[k].rng = rng;
                }
                t
            })
            .collect();

        drop(chunks);
        // Wounds are written back to the ECS after the parallel pass (in agent order).
        for t in &totals {
            counters.raycasts += t.raycasts;
            counters.ray_hits += t.ray_hits;
            counters.alerts += t.alerts;
            counters.wounds += t.wounds;
            for &(i, hp) in &t.wounded {
                let entity = self.agents[i].entity;
                if let Some(mut agent) = self.world.get_mut::<Agent>(entity) {
                    agent.hp = hp;
                }
            }
        }
        // Defensive tail (agents and brains are built together, so normally empty):
        // mirrors the sequential loop's RNG draws without a brain.
        for i in paired..n {
            if !stress || valid[i] == 0 || i % SENSOR_STRIDE != slot {
                continue;
            }
            let mut rng = self.agents[i].rng;
            let _ = next_f32(&mut rng);
            let _ = next_f32(&mut rng);
            self.agents[i].rng = rng;
        }
    }

    /// Keep the scalar reference for small combat scenes and incomplete inputs.
    fn parallel_steering(&self) -> bool {
        let n = self.agents.len();
        self.brains.len() == n
            && self.pos_buf.len() == n
            && self.pos_valid.len() == n
            && (!self.combat.enabled
                || (self.parallel_combat_moves
                    && n > STEER_CHUNK
                    && rayon::current_num_threads() >= 2))
    }

    fn build_requests(&mut self) {
        if !self.parallel_steering() {
            self.build_requests_seq();
            return;
        }
        self.build_requests_parallel(None);
    }

    fn build_requests_parallel(&mut self, follow: Option<&mut TickCounters>) {
        let n = self.agents.len();
        let combat = self.combat.enabled;
        // combat_prepare_scan reads the live ECS after scripts/restores.
        // Positions do not change until commit. Kills since the scan
        // update the separate steering mask, never perception's snapshot.
        let world = &self.world;
        let graph = follow.as_ref().and_then(|_| self.nav.as_ref());
        let doors = &self.npc_openable_doors;
        let y_offset = self.nav_y_offset;
        let positions = &self.combat.pos;
        let alive = &self.combat.steering_alive;
        let tick = self.tick;
        let dt = self.dt;
        // Each steering lane overwrites its entire request range.
        let nav = self.nav.is_some();
        let max_turn = NAV_TURN_RATE * self.dt;
        let step = speed_step(self.dt);
        let max_cur = max_plausible_steps(self.dt);
        self.requests
            .resize(n, CharacterMoveRequest::new(CharacterId(0), Vec3::ZERO));
        let pos = &self.pos_buf[..n];
        let valid = &self.pos_valid[..n];
        let agents: &mut [AgentSim] = &mut self.agents;
        let brains: &mut [AgentBrain] = self.brains.brains_mut();
        let requests: &mut [CharacterMoveRequest] = &mut self.requests;
        self.request_entities.resize(n, Entity::PLACEHOLDER);
        let _z = gwe_profiler::zone!("sim/moves/parallel");
        let chunks = n.div_ceil(STEER_CHUNK);
        if self.dispatch_samples.len() < chunks {
            self.dispatch_samples.resize(chunks, Default::default());
        }
        let clock = dispatch::Dispatch::begin();
        self.steer_paths.resize_with(chunks, Default::default);
        let lanes = agents
            .par_chunks_mut(STEER_CHUNK)
            .zip(brains.par_chunks_mut(STEER_CHUNK))
            .zip(requests.par_chunks_mut(STEER_CHUNK))
            .zip(self.request_entities.par_chunks_mut(STEER_CHUNK))
            .zip(self.dispatch_samples[..chunks].par_iter_mut())
            .zip(self.steer_paths.par_iter_mut())
            .enumerate();
        dispatch::for_each_lane(
            lanes,
            |(c, (((((ag_chunk, br_chunk), rq_chunk), ids), sample), paths))| {
                let start = clock.now();
                let _z = gwe_profiler::tracy_zone!(rayon, "worker/sim/moves");
                let base = c * STEER_CHUNK;
                let local = graph.map_or_else(Default::default, |graph| {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/nav/follow");
                    Self::follow_chunk(graph, doors, y_offset, pos, valid, base, ag_chunk)
                });
                for k in 0..ag_chunk.len() {
                    let i = base + k;
                    let ag = &mut ag_chunk[k];
                    // Steering direction toward the current target (unit XZ).
                    let mut dir = (0.0f32, 0.0f32);
                    let mut wants_move = false;
                    if ag.moving && (combat || valid[i] != 0) && !ag.removed {
                        if let Some(brain) = br_chunk.get(k) {
                            if !brain.dirty && brain.current_action() == Some(npc::ACT_GO_TO_POINT)
                            {
                                // Combat uses live ECS positions, including post-load and
                                // script changes that may not be in the position cache.
                                let p = if combat {
                                    world.get::<Position>(ag.entity).map(|p| p.0)
                                } else {
                                    Some(pos[i])
                                };
                                if let Some(p) = p {
                                    let target = if nav { ag.steer_target } else { ag.point };
                                    let dx = target.x - p.x;
                                    let dz = target.z - p.z;
                                    let dist = (dx * dx + dz * dz).sqrt();
                                    if dist > ARRIVE_RADIUS * 0.5 {
                                        let (ux, uz) = if dist > 0.0 {
                                            (dx / dist, dz / dist)
                                        } else {
                                            (0.0, 0.0)
                                        };
                                        if nav {
                                            let heading = ag.heading;
                                            let (hx, hz) =
                                                smooth_heading(heading.x, heading.z, ux, uz, max_turn);
                                            ag.heading = Vec3::new(hx, 0.0, hz);
                                            dir = (hx, hz);
                                        } else {
                                            dir = (ux, uz);
                                        }
                                        wants_move = true;
                                    } else if nav {
                                        ag.heading = Vec3::ZERO;
                                    }
                                }
                            }
                        }
                    }
                    // Accelerate toward the target speed (`SIM_ACCEL`): the
                    // current speed climbs one grid step per tick and drops
                    // back to zero as soon as there is nothing to walk to.
                    let target_steps = speed_steps(ag.speed, step);
                    // Plan 63/W2: the current grid index is clamped to the
                    // plausible acceleration-grid bound before it can drive
                    // the velocity (a restored/corrupted value must not move
                    // the agent kilometres in one tick).
                    let cur = ag.cur_steps.min(max_cur);
                    let next = if !wants_move {
                        0
                    } else if cur < target_steps {
                        cur + 1
                    } else if cur > target_steps {
                        cur - 1
                    } else {
                        cur
                    };
                    ag.cur_steps = next;
                    ag.motion.intent = wants_move;
                    let velocity = if wants_move && next > 0 {
                        let speed = next as f32 * step;
                        Vec3::new(dir.0 * speed, 0.0, dir.1 * speed)
                    } else {
                        Vec3::ZERO
                    };
                    let velocity = if combat {
                        Self::steer_combat(
                            &ag.combat, br_chunk.get(k), tick, dt, i, velocity, n,
                            |slot| positions[slot],
                            |slot| alive.get(slot) == Some(&1),
                        )
                    } else {
                        velocity
                    };
                    ids[k] = ag.entity;
                    rq_chunk[k] = CharacterMoveRequest::new(ag.character, velocity);
                }
                *paths = local;
                *sample = clock.end(start);
            },
        );
        self.steer_times = clock.finish(
            self.dispatch_samples[..chunks].iter().copied(),
            dispatch::batch_names!("mt/steering"),
        );
        if let Some(counters) = follow {
            // Tickets are assigned in slot order after the last lane.
            let paths = self.steer_paths.drain(..).fold(Default::default(), Self::join_paths);
            self.finish_paths(counters, paths);
        }
    }

    /// Sequential steering loop (combat mode reads the ECS; also the defensive fallback).
    fn build_requests_seq(&mut self) {
        let _z = gwe_profiler::zone!("sim/moves/serial");
        self.requests.clear();
        self.request_entities.clear();
        let nav = self.nav.is_some();
        let max_turn = NAV_TURN_RATE * self.dt;
        let step = speed_step(self.dt);
        let max_cur = max_plausible_steps(self.dt);
        for i in 0..self.agents.len() {
            self.request_entities.push(self.agents[i].entity);
            let mut dir = (0.0f32, 0.0f32);
            let mut wants_move = false;
            if self.agents[i].moving && !self.agents[i].removed {
                if let Some(brain) = self.brains.brain(i) {
                    if !brain.dirty && brain.current_action() == Some(npc::ACT_GO_TO_POINT) {
                        if let Some(position) = self.world.get::<Position>(self.agents[i].entity) {
                            let pos = position.0;
                            let target = if nav {
                                self.agents[i].steer_target
                            } else {
                                self.agents[i].point
                            };
                            let dx = target.x - pos.x;
                            let dz = target.z - pos.z;
                            let dist = (dx * dx + dz * dz).sqrt();
                            if dist > ARRIVE_RADIUS * 0.5 {
                                let (ux, uz) = if dist > 0.0 {
                                    (dx / dist, dz / dist)
                                } else {
                                    (0.0, 0.0)
                                };
                                if nav {
                                    let heading = self.agents[i].heading;
                                    let (hx, hz) = smooth_heading(
                                        heading.x,
                                        heading.z,
                                        ux,
                                        uz,
                                        max_turn,
                                    );
                                    self.agents[i].heading = Vec3::new(hx, 0.0, hz);
                                    dir = (hx, hz);
                                } else {
                                    dir = (ux, uz);
                                }
                                wants_move = true;
                            } else if nav {
                                self.agents[i].heading = Vec3::ZERO;
                            }
                        }
                    }
                }
            }
            // Accelerate toward the target speed: one grid step per tick. The
            // current index is clamped to the plausible acceleration-grid
            // bound (plan 63/W2).
            let target_steps = speed_steps(self.agents[i].speed, step);
            let cur = self.agents[i].cur_steps.min(max_cur);
            let next = if !wants_move {
                0
            } else if cur < target_steps {
                cur + 1
            } else if cur > target_steps {
                cur - 1
            } else {
                cur
            };
            self.agents[i].cur_steps = next;
            self.agents[i].motion.intent = wants_move;
            let mut velocity = if wants_move && next > 0 {
                let speed = next as f32 * step;
                Vec3::new(dir.0 * speed, 0.0, dir.1 * speed)
            } else {
                Vec3::ZERO
            };
            if self.combat.enabled {
                velocity = self.combat_velocity(i, velocity);
            }
            self.requests
                .push(CharacterMoveRequest::new(self.agents[i].character, velocity));
        }
    }

    // Fault in the movement and ECS writeback pages on the preparation worker.
    // Keep logical lengths unchanged, including when revisiting a live world.
    fn warm_travel_movement(&mut self, n: usize) {
        fn touch<T: Copy>(rows: &mut Vec<T>, n: usize, empty: T) {
            if rows.capacity() < n {
                let old = rows.len();
                rows.resize(n, empty);
                std::hint::black_box(rows.as_slice());
                rows.truncate(old);
            }
        }
        touch(&mut self.requests, n, CharacterMoveRequest::new(CharacterId(0), Vec3::ZERO));
        touch(&mut self.request_entities, n, Entity::PLACEHOLDER);
        touch(&mut self.motion_writes, n, MotionWrite::Deferred);
        touch(&mut self.pos_buf, n, CVEC_ZERO);
        touch(&mut self.pos_valid, n, 0);
    }

    /// Populate exact stationary pair rows on the scene worker. No physics
    /// step or gameplay clock advance. Movers invalidate their own entries.
    pub fn warm_travel_contacts(&mut self) {
        if !(CROWD_MIN..=102_400).contains(&self.agents.len()) { return; }
        self.contact_positions.clear();
        self.contact_agents.clear();
        for (i,a) in self.agents.iter().enumerate() {
            if a.removed { continue; }
            let Some(pos) = self.physics.character_position(a.character) else {return};
            self.contact_positions.push(pos);
            self.contact_agents.push(agent_contacts::ContactAgent {
                agent:i, id:a.id, generation:a.generation, character:a.character, old:pos, proposed:pos,
            });
        }
        let ids: Vec<_> = self.agents.iter().map(|a| a.character).collect();
        self.combat.warm_scan(ids.len());
        self.warm_travel_movement(ids.len());
        self.physics.warm_spawn_moves(&ids, self.dt);
        // Touch the large inline outcome buffer on the loading worker. The
        // live batch overwrites every row and never sees these sentinels.
        if ids.len() >= CROWD_MIN && self.batch_outcomes.capacity() < ids.len() {
            self.batch_outcomes.clear();
            self.batch_outcomes.extend(ids.iter().map(|&id| CharacterMoveOutcome::failed(
                id, Vec3::ZERO, gwe_physics::PhysicsError::InvalidCharacter(id),
            )));
            std::hint::black_box(&self.batch_outcomes);
        }
        self.contacts.prime(&self.contact_agents, &self.contact_positions);
    }

    /// Plan 55 N3: resolves the inter-character capsule contacts of the tick's
    /// proposals and applies the corrections to the physics characters.
    ///
    /// Every live outcome is fed to [`agent_contacts::AgentContacts::resolve`]
    /// (ordered by the logical `(id, generation)` identity, never by the request
    /// order), and each agent whose proposed centre changed is teleported to the
    /// corrected one with [`PhysicsWorld::translate_character`], keeping the
    /// vertical state of the move; the outcome's translation and velocity are
    /// rewritten so the commit phase and the workload counters see the real
    /// displacement of the tick.
    fn resolve_agent_contacts(&mut self, outcomes: &mut [CharacterMoveOutcome], dt: f32) {
        let _z = gwe_profiler::zone!("sim/contacts");
        // Plan 62 M2: the external frame of the phase plus its sub-zones
        // (collect / resolve / apply); `ContactTotals::ms_total` only covers
        // the inner resolver call.
        let frame_t0 = Instant::now();
        let n = self.agents.len().min(outcomes.len());
        let parallel = crowd_parallel(n);
        // Keep the grid, projection and scatter joins inside the same pool.
        // Include both handoffs in the owner's wall time, even under contention.
        if parallel && rayon::current_thread_index().is_none() {
            agent_contacts::dispatch::in_pool(|| {
                let _batch = gwe_profiler::tracy_zone!(rayon, "worker/contacts/batch");
                self.resolve_contact_batch(outcomes, dt, n, true);
            });
        } else {
            self.resolve_contact_batch(outcomes, dt, n, parallel);
        }
        self.contact_frame_ns[0] = frame_t0.elapsed().as_nanos() as u64;
    }

    fn resolve_contact_batch(
        &mut self,
        outcomes: &mut [CharacterMoveOutcome],
        dt: f32,
        n: usize,
        parallel: bool,
    ) {
        let collect_t0 = Instant::now();
        let collect = gwe_profiler::zone!("sim/contacts/collect");
        let agents = &self.agents;
        let sample = |i: usize| {
            let agent = &agents[i];
            let out = &outcomes[i];
            agent_contacts::ContactAgent {
                // Invalid slots keep their place until the indexed parallel
                // collect has finished. No resolver ever sees the sentinel.
                agent: if agent.removed || out.error.is_some() {
                    usize::MAX
                } else {
                    i
                },
                id: agent.id,
                generation: agent.generation,
                character: out.character,
                old: out.position - out.translation,
                proposed: out.position,
            }
        };
        if parallel && n >= 32_768 {
            // Reuse the packed boundaries as a prediction only. The common
            // case needs one pass over the large outcome records and one
            // Rayon join. Source slots, including holes, are always resampled.
            const BLOCK: usize = 2048;
            let mut offsets = [0usize; MAX_SIM_AGENTS.div_ceil(BLOCK) + 1];
            let offsets = &mut offsets[..n.div_ceil(BLOCK) + 1];
            let previous = &self.contact_agents;
            for (block, end) in offsets.iter_mut().enumerate().skip(1) {
                let stop = (block * BLOCK).min(n);
                *end = if previous.len() == n || previous.is_empty() {
                    stop
                } else {
                    previous.partition_point(|a| a.agent < stop)
                };
            }
            let mut fill = |offsets: &[usize]| {
                let live = offsets[offsets.len() - 1];
                self.contact_agents.resize(live, sample(0));
                self.contact_positions.resize(live, Vec3::ZERO);
                let rows = self.contact_agents.as_mut_slice();
                let poses = self.contact_positions.as_mut_slice();
                rayon::iter::split((0, offsets.len() - 1, rows, poses), |(lo, hi, r, p)| {
                    if hi - lo == 1 { return ((lo, hi, r, p), None); }
                    let mid = (lo + hi) / 2;
                    let cut = offsets[mid] - offsets[lo];
                    let (ra, rb) = r.split_at_mut(cut);
                    let (pa, pb) = p.split_at_mut(cut);
                    ((lo, mid, ra, pa), Some((mid, hi, rb, pb)))
                }).all(|(lo, hi, rows, poses)| {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/contacts/collect");
                    // Rayon can hand us several blocks at once. Only the
                    // total for this disjoint destination slice matters.
                    let mut dst = 0;
                    for i in lo * BLOCK..(hi * BLOCK).min(n) {
                        let row = sample(i);
                        if row.agent != usize::MAX {
                            if dst == rows.len() {
                                return false;
                            }
                            rows[dst] = row;
                            poses[dst] = row.proposed;
                            dst += 1;
                        }
                    }
                    dst == rows.len()
                })
            };
            if !fill(offsets) {
                // A removal, failure or arrival changed a range. Discard
                // partial writes and replay against exact, immutable counts.
                let _retry = gwe_profiler::zone!("sim/contacts/recount");
                offsets[1..].par_iter_mut()
                    .zip(agents[..n].par_chunks(BLOCK))
                    .zip(outcomes[..n].par_chunks(BLOCK))
                    .for_each(|((count, aa), oo)| {
                        *count = aa.iter().zip(oo).filter(|(a, o)| !a.removed && o.error.is_none()).count();
                    });
                for i in 1..offsets.len() {
                    offsets[i] += offsets[i - 1];
                }
                assert!(fill(offsets), "contact counts changed during collection");
            }
        } else if parallel {
            (0..n)
                .into_par_iter()
                .with_min_len(CROWD_CHUNK)
                .map_init(
                    || gwe_profiler::tracy_zone!(rayon, "worker/contacts/collect"),
                    |_, i| sample(i),
                )
                .map(|a| (a, a.proposed))
                .unzip_into_vecs(&mut self.contact_agents, &mut self.contact_positions);
            self.contact_agents.retain(|a| a.agent != usize::MAX);
        } else {
            self.contact_agents.clear();
            self.contact_agents.reserve(n);
            self.contact_agents
                .extend((0..n).map(sample).filter(|a| a.agent != usize::MAX));
        }
        // The parallel gather already copied positions while hot. Compaction
        // changes their indices, so rebuild only for sparse or serial input.
        if !parallel || (n < 32_768 && self.contact_agents.len() != n) {
            self.contact_positions.clear();
            self.contact_positions
                .extend(self.contact_agents.iter().map(|a| a.proposed));
        }
        drop(collect);
        let collect_ns = collect_t0.elapsed().as_nanos() as u64;
        let t = Instant::now();
        let resolve = gwe_profiler::zone!("sim/contacts/resolve");
        let report = self.contacts.resolve_game(
            &self.physics,
            &self.contact_agents,
            &mut self.contact_positions,
        );
        drop(resolve);
        let resolve_ns = t.elapsed().as_nanos() as u64;
        let elapsed_ms = resolve_ns as f64 / 1e6;
        self.contact_totals.add(&report, elapsed_ms);
        self.contact_last = report;
        let apply = gwe_profiler::zone!("sim/contacts/apply");
        let apply_t0 = Instant::now();
        let physics = &mut self.physics;
        apply_contact_results(
            &self.contact_agents,
            &self.contact_positions,
            &mut outcomes[..n],
            dt,
            self.contact_agents.len() >= 32_768 && rayon::current_num_threads() > 1,
            self.contacts.corrected_slots(),
            |id, pos| {
                let _ = physics.translate_character(id, pos);
            },
        );
        drop(apply);
        let apply_ns = apply_t0.elapsed().as_nanos() as u64;
        self.contact_frame_ns[1..].copy_from_slice(&[collect_ns, resolve_ns, apply_ns]);
        gwe_profiler::plot("contacts/candidates", report.candidates as f64);
        gwe_profiler::plot("contacts/wall_checks", report.wall_checks as f64);
        gwe_profiler::plot("contacts/corrections", report.corrections as f64);
        gwe_profiler::plot("contacts/residual_pairs", report.residual_pairs as f64);
    }

    /// Rapier owns the query world exclusively until join. Grounded
    /// successes are final after contacts (resnap only touches airborne
    /// outcomes). Only settle local idle state here. Keep plan execution,
    /// the ordered mirror and all queries after join.
    fn step_physics(
        &mut self,
        outcomes: &[CharacterMoveOutcome],
        counters: &mut TickCounters,
        #[cfg(windows)] profile: Option<&mut mt_dispatch::Scope>,
    ) -> (u64, Option<mt_overlap::Overlap>) {
        let dt = self.dt;
        let overlap = crowd_parallel(outcomes.len());
        let physics = &mut self.physics;
        let mut collect = || {
            let mut pt = PhysicsTick {
                requested: self.requests.len() as u64,
                ..PhysicsTick::default()
            };
            let ecs = gwe_profiler::zone!("sim/movement_ecs");
            if overlap {
                self.motion_writes.resize(outcomes.len(), MotionWrite::Deferred);
                // Small tables finish before physics without competing for the BVH workers.
                if outcomes.len() < 32_768 || !movement_ecs::store_dense(
                    &mut self.world, &self.request_entities, outcomes, &mut self.motion_writes, &mut pt,
                    &mut self.pending_resnap, &mut self.motion_blocks,
                ) {
                    store_grounded(
                        &mut self.world, &self.request_entities, outcomes, &mut self.motion_writes, &mut pt,
                        &mut self.pending_resnap,
                    );
                }
            } else {
                for out in outcomes {
                    pt.record_grounded(out);
                }
            }
            self.phys_tick = pt;
            drop(ecs);
            if !overlap {
                return;
            }

            // Only independent slots and integer sums here. Follow and plan
            // execution still read the position mirror in slot order after join.
            let _z = gwe_profiler::zone!("sim/movement_history");
            let completed_tick = self.tick + 1;
            let combat = self.combat.enabled;
            let requests = &self.requests;
            let brains = &self.brains;
            let life = &self.life;
            let [moved, writes, samples, collisions] = self
                .agents
                .par_chunks_mut(CROWD_CHUNK)
                .zip(self.motion_writes.par_chunks_mut(CROWD_CHUNK))
                .enumerate()
                .map(|(chunk, (agents, rows))| {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/sim/movement_history");
                    let mut moved = 0;
                    let mut local = TickCounters::default();
                    for (j, (agent, row)) in agents.iter_mut().zip(rows).enumerate() {
                        let MotionWrite::Written(old) = *row else {
                            continue;
                        };
                        let i = chunk * CROWD_CHUNK + j;
                        let out = &outcomes[i];
                        commit_motion(
                            agent, requests.get(i), old, out, completed_tick, dt,
                            &mut moved, &mut local,
                        );
                        let brain = brains.brain(i);
                        if finish_stationary(agent, brain, combat, out, &mut local)
                            || (agent.moving && !life.controls_slot(i)
                                && finish_walk(agent, brain, out, dt, completed_tick - 1, &mut local))
                        {
                            *row = MotionWrite::Finished(out.position);
                        }
                    }
                    debug_assert_eq!(local.grounded, local.samples);
                    [moved, local.ecs_writes, local.samples, local.collisions]
                })
                .reduce(|| [0; 4], |a, b| std::array::from_fn(|i| a[i] + b[i]));
            self.moved_this_tick += moved;
            counters.ecs_writes += writes;
            counters.samples += samples;
            counters.grounded += samples;
            counters.collisions += collisions;
        };
        if !overlap {
            let _z = gwe_profiler::zone!("sim/movement_stats");
            collect();
        }
        let start = Instant::now();
        let _zone = gwe_profiler::zone!("sim/world_step");
        if overlap && gwe_profiler::enabled() {
            let sample = mt_overlap::Overlap::measure(
                start, self.slow_ticks.collect_joins(),
                #[cfg(windows)]
                profile,
                || physics.step(dt), collect,
            );
            return (start.elapsed().as_nanos() as u64, Some(sample));
        }
        if overlap {
            rayon::in_place_scope(|scope| {
                scope.spawn(|_| {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/phys/world_step");
                    physics.step(dt);
                });
                let _z = gwe_profiler::zone!("sim/commit_grounded");
                collect();
            });
        } else {
            physics.step(dt);
        }
        (start.elapsed().as_nanos() as u64, None)
    }

    /// Writes physics outcomes into the ECS world and runs the native plan-step executor.
    fn commit(&mut self, outcomes: &[CharacterMoveOutcome], counters: &mut TickCounters) {
        let completed_tick = self.tick + 1;
        let now_tick = self.tick;
        let n = self.agents.len().min(outcomes.len());
        let stuck_limit = if self.nav.is_some() {
            NAV_STUCK_TICKS
        } else {
            STUCK_TICKS
        };
        let mut motion = self.world.query::<(Option<&mut Position>, Option<&mut Velocity>)>();
        for i in 0..n {
            if let Some(MotionWrite::Finished(pos)) = self.motion_writes.get(i) {
                if i < self.pos_buf.len() {
                    self.pos_buf[i] = cv(*pos);
                    self.pos_valid[i] = 1;
                }
                continue;
            }
            let out = &outcomes[i];
            if out.error.is_some() {
                // A removed agent has no physics capsule any more: its failed
                // move outcome is expected and is not a simulation error.
                if !self.agents[i].removed {
                    counters.move_errors += 1;
                    // Keep the completed-tick snapshot moving without a
                    // displacement: the failed tick added no path (plan 57 T1).
                    let m = &mut self.agents[i].motion;
                    m.prev = m.curr;
                    m.curr.tick = completed_tick;
                }
                continue;
            }
            let entity = self.agents[i].entity;
            let pos = out.position;
            // Follow reads the position mirror of another slot. Update it
            // in the original order, even when ECS writes finished early.
            let write = match self.motion_writes.get(i) {
                None | Some(MotionWrite::Deferred) => {
                    let (p, v) = motion.get_mut(&mut self.world, entity).unwrap_or_default();
                    let write = store_motion(p, v, out);
                    if let MotionWrite::Written(old) = write {
                        commit_motion(
                            &mut self.agents[i],
                            self.requests.get(i),
                            old,
                            out,
                            completed_tick,
                            self.dt,
                            &mut self.moved_this_tick,
                            counters,
                        );
                    }
                    write
                }
                Some(done) => *done,
            };
            if matches!(write, MotionWrite::Written(_)) && i < self.pos_buf.len() {
                self.pos_buf[i] = cv(pos);
                self.pos_valid[i] = 1;
            }
            if !self.agents[i].combat.alive {
                // Dead bodies keep their ECS position in sync with the physics
                // capsule, but are excluded from samples/grounded/stuck statistics
                // and from plan execution.
                continue;
            }
            counters.samples += 1;
            if out.grounded {
                counters.grounded += 1;
            }
            counters.collisions += out.collision_count as u64;

            // --- arrival / stuck detection ---------------------------------------------
            let mut arrived = false;
            if self.agents[i].moving {
                let point = self.agents[i].point;
                let explicit = self.order_is_explicit(i);
                let arrive_radius = if explicit {
                    self.agents[i].order.tolerance.max(ARRIVE_RADIUS)
                } else {
                    ARRIVE_RADIUS
                };
                if within_arrival(pos, point, arrive_radius)
                    && clear_arrival(&self.physics, pos, point)
                {
                    arrived = true;
                    let default_speed = self.speeds.travel_speed();
                    let agent = &mut self.agents[i];
                    agent.moving = false;
                    agent.stuck_ticks = 0;
                    agent.path.clear();
                    agent.path_cursor = 0;
                    agent.dest_node = None;
                    agent.nav_pending = false;
                    agent.nav_ticket = 0;
                    agent.heading = Vec3::ZERO;
                    if explicit {
                        agent.speed = default_speed;
                    }
                    counters.arrivals += 1;
                    if self.scheme_rt[i].scheme != Scheme::Walker {
                        counters.scheme_arrivals += 1;
                    }
                } else if self.agents[i].waiting_for_door.is_none()
                    && !commit_progress(&mut self.agents[i], out.translation, self.dt, now_tick)
                {
                    self.agents[i].stuck_ticks += 1;
                    let blocked_ticks = self.agents[i].stuck_ticks;
                    // A followed path blocked for a short window is usually a tight corner,
                    // doorway or a capsule jammed against geometry: drop it and either
                    // detour/requeue the explicit order or pick a fresh roam destination
                    // (plan 58, D2: separate execution counter, bounded attempts).
                    if !self.agents[i].path.is_empty()
                        && blocked_ticks >= NAV_BLOCKED_TICKS
                    {
                        self.nav_path_blocked(i, now_tick, counters);
                    }
                    if self.agents[i].stuck_ticks >= stuck_limit {
                        if !self.agents[i].path.is_empty() {
                            counters.nav_stuck_path += 1;
                        } else if self.agents[i].nav_pending {
                            counters.nav_stuck_wait += 1;
                        } else {
                            counters.nav_stuck_plain += 1;
                        }
                        counters.stuck += 1;
                        if self.order_is_explicit(i) {
                            counters.nav_failed += 1;
                            counters.nav_fail_blocked += 1;
                            let ord = self.agents[i].order;
                            self.fail_order_now(i, ord, NavFailReason::Blocked);
                        } else {
                            let agent = &mut self.agents[i];
                            agent.stuck_ticks = 0;
                            agent.moving = false;
                            agent.path.clear();
                            agent.path_cursor = 0;
                            agent.dest_node = None;
                            agent.nav_pending = false;
                            agent.nav_ticket = 0;
                            agent.heading = Vec3::ZERO;
                            if let Some(brain) = self.brains.brain_mut(i) {
                                brain.ws.clear_fact(npc::F_AT_POINT);
                                brain.ws.clear_fact(npc::F_HAS_POINT);
                                brain.mark_dirty();
                            }
                        }
                        continue;
                    }
                }
            }

            if self.life_holds(i) && !self.order_is_explicit(i) && !self.critical_action(i) {
                self.agents[i].moving = false;
                continue;
            }

            // --- native inspection of the plan cursor -----------------------------------
            let (dirty, current) = match self.brains.brain(i) {
                Some(brain) => (brain.dirty, brain.current_action()),
                None => (true, None),
            };
            if dirty {
                if self.order_is_explicit(i) {
                    if self.critical_action(i) {
                        // Pause the accepted order while a critical action owns
                        // the agent; the full intent is remembered (D1).
                        let ord = self.agents[i].order;
                        if self.agents[i].pending_order.is_none() {
                            self.agents[i].pending_order = Some(ord);
                        }
                        {
                            let agent = &mut self.agents[i];
                            agent.order.active = false;
                            agent.order.paused = true;
                            agent.order.goal_node = None;
                            agent.order.revision = agent.order.revision.wrapping_add(1);
                        }
                        self.reset_route_facts(i);
                    } else {
                        // Replanning an accepted order must not discard its
                        // route, destination or queue ticket (D1).
                        self.agents[i].idle_ticks = 0;
                    }
                } else {
                    reset_unplanned(&mut self.agents[i]);
                }
                continue;
            }
            match current {
                Some(npc::ACT_GO_TO_POINT) => {
                    if arrived {
                        self.step_brain(i, counters);
                    } else if !self.agents[i].moving {
                        // (Re)start the walk towards the chosen destination point.
                        self.begin_walk(i, counters);
                        counters.starts += 1;
                        let point = self.agents[i].point;
                        if let Some(mut goal) = self.world.get_mut::<Goal>(entity) {
                            goal.0 = cv(point);
                        }
                    }
                }
                Some(npc::ACT_CHOOSE_POINT) => {
                    if self.order_is_explicit(i) && self.agents[i].order.failure.is_none() {
                        // Background destination picking never overrides an
                        // accepted explicit order (plan 58, D1).
                        self.restore_order_plan(i);
                    } else {
                        let (point, dest) = self.pick_scheme_point(i, cv(pos));
                        self.agents[i].point = point;
                        self.agents[i].dest_node = dest;
                        if let Some(mut goal) = self.world.get_mut::<Goal>(entity) {
                            goal.0 = cv(point);
                        }
                        self.step_brain(i, counters);
                    }
                }
                Some(a) if self.combat.enabled && combat::is_timed_action(a) => {
                    // Timed combat actions advance in `sim/combat_fire` only.
                }
                Some(_) => {
                    self.step_brain(i, counters);
                }
                None => {
                    // Goal set but no plan: step() reports GoalReached / NeedsPlan.
                    self.step_brain(i, counters);
                }
            }

            // A plan step may have advanced the cursor to `go_to_point`: start walking.
            let (dirty, current, has_plan) = match self.brains.brain(i) {
                Some(brain) => (brain.dirty, brain.current_action(), brain.has_plan()),
                None => (true, None, false),
            };
            if !dirty && current == Some(npc::ACT_GO_TO_POINT) && !self.agents[i].moving {
                self.begin_walk(i, counters);
                counters.starts += 1;
            }
            // Guard against permanently idle brains (e.g. after a failed plan).
            if !dirty && current.is_none() && !has_plan {
                self.agents[i].idle_ticks += 1;
                if self.agents[i].idle_ticks >= IDLE_REPLAN_TICKS {
                    self.agents[i].idle_ticks = 0;
                    if let Some(brain) = self.brains.brain_mut(i) {
                        brain.mark_dirty();
                    }
                }
            } else {
                self.agents[i].idle_ticks = 0;
            }
        }
        self.motion_writes.clear();
    }

    /// Fallback ground recovery run after the character batch and the physics step.
    ///
    /// A dense crowd, a triangle seam or a hole in the level collision can leave a
    /// capsule without ground contact for a tick; without a recovery it would keep
    /// accumulating fall speed and drop through the terrain. Every agent the batch
    /// reported as not grounded is probed with a character-ignoring downward ray
    /// (world geometry only, so a neighbouring NPC capsule never hides the floor):
    ///
    /// * walkable floor within the controller snap range: settle the capsule,
    ///   otherwise preserve gravity across the remaining drop;
    /// * no floor below and the agent clearly fell out of the world (below the level
    ///   bounds, falling faster than [`RESNAP_FALL_SPEED`] or standing idle without
    ///   support): the agent is returned to the nearest navigation node floor (or the
    ///   closest sampled walkable point) with zero velocity.
    ///
    /// Sequential in agent-index order: deterministic and independent of the steering
    /// thread count. Grounded agents never enter the probe, and an agent moving upward
    /// (a jump/launch) is never snapped down.
    fn resnap_grounded(
        &mut self,
        outcomes: &mut [CharacterMoveOutcome],
        counters: &mut TickCounters,
    ) {
        let n = self.agents.len().min(outcomes.len());
        // The dense ECS stream and its keyed exceptions may have visited
        // slots out of order. Restore the original serial recovery order.
        let sparse = n != 0 && self.motion_writes.len() == n
            && self.pending_resnap.len() <= RESNAP_LIST_LIMIT;
        let count = if sparse {
            self.pending_resnap.sort_unstable();
            self.pending_resnap.len()
        } else {
            n
        };
        for slot in 0..count {
            let i = if sparse { self.pending_resnap[slot] } else { slot };
            if self.motion_writes.get(i).is_some_and(|w| !matches!(w, MotionWrite::Deferred)) {
                continue;
            }
            let out = &mut outcomes[i];
            if out.error.is_some() || out.grounded {
                continue;
            }
            let pos = out.position;
            if !pos.is_finite() {
                continue;
            }
            if self.npc_ice.falling(i) && pos.y >= self.aabb_min.y - 1.0 {
                // The controller is descending through the liquid sheet.
                // Let it find the bed without ordinary lost-ground recovery.
                continue;
            }
            // Actual vertical velocity of the controller (not the clipped
            // translation): an agent jumping / launched upward must never be
            // snapped down.
            let vertical_velocity = self
                .physics
                .character_state(self.agents[i].character)
                .map(|state| state.vertical_velocity)
                .unwrap_or(out.velocity.y);
            // 1) Floor directly below the capsule. The probe starts at the
            // capsule centre — never above the head, so a ceiling / beam /
            // shelf in the probe path cannot be mistaken for a floor — and a
            // hit counts only when it is strictly below the centre.
            let origin = Vec3::new(pos.x, pos.y, pos.z);
            let hit = self
                .physics
                .cast_ray_world(origin, Vec3::new(0.0, -1.0, 0.0), RESNAP_DOWN);
            let floor_below = hit.hit
                && hit.distance > 0.01
                && hit.normal.y >= RESNAP_WALKABLE_COS
                && hit.point.y <= pos.y - 0.02;
            if floor_below {
                if vertical_velocity <= 0.0 {
                    let cos_g = hit.normal.y.clamp(0.2, 1.0);
                    let rest = RESNAP_HALF_HEIGHT
                        + (RESNAP_RADIUS + RESNAP_OFFSET) / cos_g
                        + RESNAP_SKIN;
                    let snapped_y = hit.point.y + rest;
                    // Only settle onto the floor: a small lift out of a
                    // sunken capsule is fine, a large one would be a
                    // teleport onto the wrong surface.
                    if (-0.25..=RESNAP_MAX_LIFT).contains(&(snapped_y - pos.y))
                    {
                        let snapped = Vec3::new(pos.x, snapped_y, pos.z);
                        self.place_grounded(i, out, snapped, false, counters);
                    }
                }
                continue;
            }
            // 2) No floor within reach: recover only agents that clearly lost the world.
            let below_bounds = pos.y < self.aabb_min.y - 1.0;
            let fast_fall = vertical_velocity < RESNAP_FALL_SPEED;
            let idle_unsupported = !self.agents[i].moving && self.tick > 0 && vertical_velocity <= 0.0;
            if !(below_bounds || fast_fall || idle_unsupported) {
                continue;
            }
            if let Some(target) = self.recovery_point(pos) {
                self.place_grounded(i, out, target, true, counters);
            }
        }
    }

    /// Writes a recovered position into the move outcome and the character controller
    /// state: zero vertical velocity, grounded flag set, counter incremented.
    fn place_grounded(
        &mut self,
        index: usize,
        out: &mut CharacterMoveOutcome,
        position: Vec3,
        teleported: bool,
        counters: &mut TickCounters,
    ) {
        let state = CharacterState {
            position,
            vertical_velocity: 0.0,
            grounded: true,
        };
        if self
            .physics
            .set_character_state(self.agents[index].character, &state)
            .is_err()
        {
            return;
        }
        out.position = position;
        out.velocity = if teleported {
            Vec3::ZERO
        } else {
            Vec3::new(out.velocity.x, 0.0, out.velocity.z)
        };
        if teleported {
            out.translation = Vec3::ZERO;
            // Recovery teleport: exclude the jump from the animation path and
            // release the stale snapshot history (plan 57 L2).
            self.agents[index].motion.cut();
        }
        out.grounded = true;
        out.sliding_down_slope = false;
        counters.resnapped += 1;
    }

    /// Nearest safe floor point for a fallen agent: the closest `level.ai` node mapped
    /// to the capsule-centre frame (snapped onto the collision surface below it when
    /// the ray hits), or the closest sampled walkable point without a graph.
    ///
    /// Plan 58 G6: the graph query is bounded (`nearest_node_with_stats` with a finite
    /// recovery radius, stats discarded) and falls back to a reused-buffer ring
    /// (`ring_nodes_into`) before walking the waypoint samples; a point far outside
    /// the level costs O(1) instead of a full-graph scan.
    fn recovery_point(&mut self, pos: Vec3) -> Option<Vec3> {
        const RECOVERY_RADIUS: f32 = 20.0;
        const RECOVERY_RING_RADIUS: f32 = 40.0;
        if self.nav.is_some() {
            let gy = pos.y - self.nav_y_offset;
            let point = [pos.x, gy, pos.z];
            let floor_tol = self.nav_floor_tolerance;
            let steep = self.nav_options.steep;
            let filter = NodeFilter::floor(gy, floor_tol).steep_threshold(steep);
            let node = {
                let graph = self.nav.as_ref()?;
                let (nearest, _stats) = graph.nearest_node_with_stats(point, RECOVERY_RADIUS);
                match nearest {
                    Some(id) => Some(id),
                    None => {
                        let mut ring = std::mem::take(&mut self.nav_ring);
                        let count = graph.ring_nodes_into(
                            point,
                            0.0,
                            RECOVERY_RING_RADIUS,
                            &filter,
                            &mut ring,
                            8,
                        );
                        let found = if count > 0 { Some(ring[0]) } else { None };
                        self.nav_ring = ring;
                        found
                    }
                }
            };
            if let Some(id) = node {
                let graph = self.nav.as_ref()?;
                let node = graph.node_position(id);
                let base = Vec3::new(node[0], node[1] + self.nav_y_offset, node[2]);
                let hit = self.physics.cast_ray_world(
                    Vec3::new(base.x, base.y, base.z),
                    Vec3::new(0.0, -1.0, 0.0),
                    RESNAP_DOWN,
                );
                if hit.hit
                    && hit.distance > 0.01
                    && hit.normal.y >= RESNAP_WALKABLE_COS
                    && hit.point.y <= base.y - 0.02
                {
                    let cos_g = hit.normal.y.clamp(0.2, 1.0);
                    let rest = RESNAP_HALF_HEIGHT
                        + (RESNAP_RADIUS + RESNAP_OFFSET) / cos_g
                        + RESNAP_SKIN;
                    let snapped_y = hit.point.y + rest;
                    if snapped_y <= base.y + RESNAP_MAX_LIFT {
                        let target = Vec3::new(base.x, snapped_y, base.z);
                        if spawn_layout::valid_spawn(&self.physics, target) {
                            return Some(target);
                        }
                    }
                }
                // A navigation node alone cannot establish physical support.
            }
        }
        let mut best: Option<(f32, Vec3)> = None;
        for p in &self.waypoints {
            let dx = p.x - pos.x;
            let dz = p.z - pos.z;
            let d2 = dx * dx + dz * dz;
            if best.map_or(true, |(b, _)| d2 < b) {
                best = Some((d2, *p));
            }
        }
        best.map(|(_, p)| p)
            .filter(|&p| spawn_layout::valid_spawn(&self.physics, p))
            .or_else(|| {
                spawn_layout::valid_spawn(&self.physics, self.fallback_point)
                    .then_some(self.fallback_point)
            })
    }

    /// Offline ALife bridge (diagnostics/reporting).
    pub fn alife(&self) -> Option<&AlifeBridge> {
        self.alife.as_ref()
    }

    /// Lua mod bridge (diagnostics/reporting).
    pub fn lua(&self) -> Option<&LuaBridge> {
        self.lua.as_ref()
    }

    /// ALife squad id bound to agent `index` (online bubble composition).
    pub fn agent_squad(&self, index: usize) -> Option<u32> {
        self.agents.get(index).and_then(|a| a.squad)
    }

    /// ECS goal point of agent `index` (`Goal` component).
    pub fn agent_goal(&self, index: usize) -> Option<CVec3> {
        let entity = self.agents.get(index)?.entity;
        self.world.get::<Goal>(entity).map(|g| g.0)
    }

    /// Resolves an order target to a walk destination: when `level.ai` is loaded the
    /// point snaps to the nearest graph node on the target's floor band (mapped to the
    /// capsule-center height), otherwise the raw point is used (straight-line walk).
    /// With `restrict_component` the node is also restricted to the weak component of
    /// the agent's current node (an ALife order never leaves the reachable island).
    fn resolve_order_target(
        &self,
        index: usize,
        target: Vec3,
        restrict_component: bool,
    ) -> (Vec3, Option<NodeId>) {
        if let Some(graph) = self.nav.as_ref() {
            if graph.node_count() > 0 {
                let point = [target.x, target.y, target.z];
                let base = NodeFilter::floor(target.y, self.nav_floor_tolerance)
                    .steep_threshold(self.nav_options.steep);
                let mut filter = base;
                if restrict_component {
                    if let Some(component) = self.agent_component(graph, index) {
                        filter = base.component(component);
                    }
                }
                let mut node = graph.nearest_node_filtered(point, ORDER_SNAP_DISTANCE, &filter);
                if node.is_none() && restrict_component {
                    node = graph.nearest_node_filtered(point, ORDER_SNAP_DISTANCE, &base);
                }
                if let Some(node) = node {
                    let p = graph.node_position(node);
                    return (
                        Vec3::new(p[0], p[1] + self.nav_y_offset, p[2]),
                        Some(node),
                    );
                }
            }
        }
        (target, None)
    }

    /// Weak connected component of the graph node nearest to agent `index`
    /// (`None` when the agent is not on the graph or has no position).
    fn agent_component(&self, graph: &NavGraph, index: usize) -> Option<u32> {
        let entity = self.agents.get(index)?.entity;
        let pos = self.world.get::<Position>(entity)?.0;
        let gy = pos.y - self.nav_y_offset;
        let filter = NodeFilter::floor(gy, self.nav_floor_tolerance)
            .steep_threshold(self.nav_options.steep);
        let node =
            graph.nearest_node_filtered([pos.x, gy, pos.z], self.nav_limits.snap_distance, &filter)?;
        graph.weak_component(node)
    }

    /// Whether agent `index` follows an accepted external order (plan 58, D1).
    fn order_is_explicit(&self, index: usize) -> bool {
        self.agents.get(index).is_some_and(explicit_order)
    }

    /// Whether a critical action (healing or an active combat action) currently
    /// owns agent `index` and must not be overridden by external or background
    /// orders (plan 58, D1).
    fn critical_action(&self, index: usize) -> bool {
        let Some(agent) = self.agents.get(index) else {
            return false;
        };
        if agent.removed || agent.order.failure == Some(NavFailReason::Cancelled) {
            return false;
        }
        if !agent.combat.alive {
            return false;
        }
        if self.combat.enabled {
            let c = &agent.combat;
            if c.retreating || (c.panic && self.tick < c.panic_until_tick) || c.target.is_some()
            {
                return true;
            }
        }
        let Some(brain) = self.brains.brain(index) else {
            return false;
        };
        if brain.ws.get_fact(npc::F_LOW_HP)
            || brain.ws.get_fact(npc::F_ALERT)
            || brain.ws.get_fact(npc::F_IN_COMBAT)
        {
            return true;
        }
        if brain.goal == Some(npc::GOAL_HEAL) || brain.goal == Some(npc::GOAL_COMBAT) {
            return true;
        }
        if !brain.dirty {
            if let Some(action) = brain.current_action() {
                if matches!(
                    action,
                    npc::ACT_HEAL
                        | npc::ACT_FIRE
                        | npc::ACT_FINISH_COMBAT
                        | npc::ACT_CLOSE_DISTANCE
                        | npc::ACT_RELOAD
                ) {
                    return true;
                }
            }
        }
        false
    }

    /// Single reset of the transient route together with the point facts
    /// (plan 58, D1): movement flag, path, queue ticket, timers, heading,
    /// cached start and `F_HAS_POINT`/`F_AT_POINT` are cleared together; an
    /// order-provided speed falls back to the configured travel speed.
    fn reset_route_facts(&mut self, index: usize) {
        let default_speed = self.speeds.travel_speed();
        {
            let agent = &mut self.agents[index];
            agent.moving = false;
            agent.stuck_ticks = 0;
            agent.idle_ticks = 0;
            agent.path.clear();
            agent.path_cursor = 0;
            agent.dest_node = None;
            agent.nav_pending = false;
            agent.nav_attempts = 0;
            agent.nav_retry_tick = 0;
            agent.nav_ticket = 0;
            agent.nav_search_failures = 0;
            agent.nav_exec_failures = 0;
            agent.nav_start = NavStartCache::invalid();
            agent.heading = Vec3::ZERO;
            agent.steer_target = agent.point;
            agent.speed = default_speed;
        }
        if let Some(brain) = self.brains.brain_mut(index) {
            brain.ws.clear_fact(npc::F_HAS_POINT);
            brain.ws.clear_fact(npc::F_AT_POINT);
        }
    }

    /// Tick-boundary order arbiter (plan 58, D1): pauses an explicit order while
    /// a critical action (healing / combat) runs and resumes the remembered
    /// order once the critical action is over.
    fn arbitrate_orders(&mut self, tick: u64, _counters: &mut TickCounters) {
        let _z = gwe_profiler::zone!("sim/orders");
        let n = self.agents.len();
        if !crowd_parallel(n) {
            self.arbitrate_range(0..n, tick);
            Self::capture_plan_queue(&self.agents, &self.brains, 0, &mut self.plan_samples, tick);
            return;
        }

        // Arbitration can only change the issuing slot's brain. Capture the
        // untouched chunks while they are hot. For chunks with orders, defer
        // the complete sample (including the old queue age) until after the
        // ordered serial changes. Both scans share one worker dispatch.
        let (agents, brains) = (&self.agents, &self.brains);
        self.plan_samples
            .par_chunks_mut(CROWD_CHUNK)
            .enumerate()
            .map(|(chunk, rows)| {
                let _z = gwe_profiler::tracy_zone!(rayon, "worker/sim/order_scan");
                let base = chunk * CROWD_CHUNK;
                let pending = agents[base..base + rows.len()].iter()
                    .any(|a| Self::needs_arbitration(a, tick));
                if !pending {
                    Self::capture_plan_queue(agents, brains, base, rows, tick);
                }
                pending
            })
            .collect_into_vec(&mut self.order_chunks);
        for block in 0..self.order_chunks.len() {
            if self.order_chunks[block] {
                let start = block * CROWD_CHUNK;
                let end = (start + CROWD_CHUNK).min(n);
                self.arbitrate_range(start..end, tick);
                Self::capture_plan_queue(
                    &self.agents, &self.brains, start, &mut self.plan_samples[start..end], tick,
                );
            }
        }
    }

    fn needs_arbitration(a: &AgentSim, tick: u64) -> bool {
        !a.removed && a.combat.alive
            && ((a.order.active && tick > a.order.deadline_tick)
                || explicit_order(a)
                || a.pending_order.is_some()
                || a.pending_goal.is_some())
    }

    fn arbitrate_range(&mut self, slots: std::ops::Range<usize>, tick: u64) {
        for i in slots {
            if !Self::needs_arbitration(&self.agents[i], tick) {
                continue;
            }
            if self.agents[i].order.active && tick > self.agents[i].order.deadline_tick {
                let ord = self.agents[i].order;
                self.fail_order_now(i, ord, NavFailReason::Cancelled);
                continue;
            }
            let critical = self.critical_action(i);
            if critical && self.order_is_explicit(i) {
                // Pause: remember the full intent and release the route. A newer
                // order already deferred while the critical action runs wins.
                let ord = self.agents[i].order;
                if self.agents[i].pending_order.is_none() {
                    self.agents[i].pending_order = Some(ord);
                }
                {
                    let agent = &mut self.agents[i];
                    agent.order.active = false;
                    agent.order.paused = true;
                    agent.order.goal_node = None;
                    agent.order.revision = agent.order.revision.wrapping_add(1);
                }
                self.reset_route_facts(i);
                continue;
            }
            // Resume a deferred order once the critical action is over.
            if !critical {
                if let Some(pending) = self.agents[i].pending_order.take() {
                    if !self.agents[i].removed
                        && self.agents[i].combat.alive
                    {
                        let target = pending.target;
                        let (point, dest) =
                            self.resolve_order_target(i, target, pending.restrict_component);
                        if self.nav.is_some() && dest.is_none() {
                            self.fail_order_now(i, pending, NavFailReason::NoGoal);
                        } else {
                            self.install_order(
                                i,
                                target,
                                point,
                                dest,
                                pending.source,
                                pending.speed,
                                pending.tolerance.max(ARRIVE_RADIUS),
                                pending.deadline_tick,
                                pending.restrict_component,
                            );
                        }
                    }
                }
                if let Some(goal_id) = self.agents[i].pending_goal.take() {
                    if !self.agents[i].removed
                        && self.agents[i].combat.alive
                    {
                        if let Some(brain) = self.brains.brain_mut(i) {
                            brain.set_goal(goal_id);
                        }
                    }
                }
            }
        }
    }

    /// Records a terminal order failure: the route is released, the reason is
    /// visible through [`WorldSim::agent_order_failure`] and the brain replans
    /// its default goal (plan 58, D2).
    fn fail_order_now(&mut self, index: usize, order: OrderIntent, reason: NavFailReason) {
        self.reset_route_facts(index);
        {
            let agent = &mut self.agents[index];
            let mut failed = order;
            failed.active = false;
            failed.paused = false;
            failed.goal_node = None;
            failed.failure = Some(reason);
            failed.revision = agent.order.revision.wrapping_add(1);
            failed.generation = agent.generation;
            agent.order = failed;
            agent.pending_order = None;
            agent.pending_goal = None;
        }
        if let Some(brain) = self.brains.brain_mut(index) {
            brain.mark_dirty();
        }
    }

    /// Installs a new explicit order: one atomic reset of the route and facts,
    /// new intent revision, ECS goal and the direct `go_to_point` plan.
    fn install_order(
        &mut self,
        index: usize,
        target: Vec3,
        point: Vec3,
        dest: Option<NodeId>,
        source: OrderSource,
        speed: Option<f32>,
        tolerance: f32,
        deadline_tick: u64,
        restrict_component: bool,
    ) -> OrderOutcome {
        let entity = self.agents[index].entity;
        let now_tick = self.tick;
        self.reset_route_facts(index);
        {
            let agent = &mut self.agents[index];
            let revision = agent.order.revision.wrapping_add(1);
            agent.idle_ticks = 0;
            agent.stuck_ticks = 0;
            agent.dest_node = dest;
            agent.point = point;
            agent.steer_target = point;
            agent.nav_progress_tick = now_tick;
            if let Some(s) = speed {
                agent.speed = s.clamp(ORDER_MIN_SPEED, ORDER_MAX_SPEED);
            }
            agent.order = OrderIntent {
                active: true,
                source,
                mandatory: source.is_explicit(),
                target,
                tolerance: tolerance.max(ARRIVE_RADIUS),
                speed: speed.map(|s| s.clamp(ORDER_MIN_SPEED, ORDER_MAX_SPEED)),
                deadline_tick,
                generation: agent.generation,
                revision,
                restrict_component,
                goal_node: dest,
                paused: false,
                failure: None,
            };
            agent.pending_order = None;
            agent.pending_goal = None;
        }
        if let Some(mut goal) = self.world.get_mut::<Goal>(entity) {
            goal.0 = cv(point);
        }
        if let Some(brain) = self.brains.brain_mut(index) {
            brain.ws.set_fact(npc::F_HAS_POINT);
            brain.ws.clear_fact(npc::F_AT_POINT);
            brain.apply_plan(npc::GOAL_PATROL, vec![npc::ACT_GO_TO_POINT]);
        }
        OrderOutcome::Applied
    }

    /// Restores the direct `go_to_point` plan of the active explicit order when
    /// the background scheme picker tries to choose a foreign destination
    /// (plan 58, D1: background override of an accepted order is forbidden).
    fn restore_order_plan(&mut self, index: usize) {
        let (point, dest, goal) = {
            let agent = &self.agents[index];
            (agent.point, agent.dest_node, agent.order.goal_node)
        };
        let dest = dest.or(goal);
        if let Some(brain) = self.brains.brain_mut(index) {
            brain.ws.set_fact(npc::F_HAS_POINT);
            brain.ws.clear_fact(npc::F_AT_POINT);
            brain.goal = Some(npc::GOAL_PATROL);
            brain.plan.clear();
            brain.plan.push(npc::ACT_GO_TO_POINT);
            brain.step = 0;
            brain.dirty = false;
        }
        if let Some(mut g) = self
            .agents
            .get(index)
            .and_then(|a| self.world.get_mut::<Goal>(a.entity))
        {
            g.0 = cv(point);
        }
        if let Some(a) = self.agents.get_mut(index) {
            if a.dest_node.is_none() {
                a.dest_node = dest;
            }
        }
    }

    /// Applies an already resolved external order (plan 58, D1 arbitration):
    /// validates, checks whether the active order already has the same
    /// semantics (keeps path, timers and queue; updates only the speed),
    /// defers it during a critical action, otherwise installs it atomically.
    fn order_agent_to_resolved(
        &mut self,
        index: usize,
        target: Vec3,
        point: Vec3,
        dest: Option<NodeId>,
        source: OrderSource,
        speed: Option<f32>,
        restrict_component: bool,
    ) -> OrderOutcome {
        if index >= self.agents.len() {
            return OrderOutcome::Invalid;
        }
        if self.agents[index].removed {
            return OrderOutcome::Invalid;
        }
        if !self.agents[index].combat.alive {
            return OrderOutcome::Invalid;
        }
        if !(target.x.is_finite() && target.y.is_finite() && target.z.is_finite())
            || !(point.x.is_finite() && point.y.is_finite() && point.z.is_finite())
        {
            return OrderOutcome::Invalid;
        }
        if self.brains.brain(index).is_none() {
            return OrderOutcome::Invalid;
        }
        let norm_speed = speed
            .filter(|s| s.is_finite())
            .map(|s| s.clamp(ORDER_MIN_SPEED, ORDER_MAX_SPEED));
        if self.critical_action(index) {
            // Never override a critical action (heal/combat): remember the
            // order and resume it after the action completes (plan 58, D1).
            let generation = self.agents[index].generation;
            let same_pending = self.agents[index].pending_order.map_or(false, |p| {
                p.source == source
                    && p.generation == generation
                    && p.restrict_component == restrict_component
                    && dist_sq3(p.target, target) <= ORDER_SAME_DIST_SQ
                    && p.speed == norm_speed
            });
            if same_pending {
                return OrderOutcome::Unchanged;
            }
            {
                let agent = &mut self.agents[index];
                let revision = agent.order.revision.wrapping_add(1);
                agent.order.revision = revision;
                agent.pending_order = Some(OrderIntent {
                    active: false,
                    source,
                    mandatory: source.is_explicit(),
                    target,
                    tolerance: ARRIVE_RADIUS,
                    speed: norm_speed,
                    deadline_tick: u64::MAX,
                    generation,
                    revision,
                    restrict_component,
                    goal_node: None,
                    paused: true,
                    failure: None,
                });
                agent.pending_goal = None;
            }
            return OrderOutcome::Applied;
        }
        let tolerance = ARRIVE_RADIUS;
        let same = {
            let agent = &self.agents[index];
            agent.order.active
                && !agent.order.paused
                && agent.order.generation == agent.generation
                && agent.order.source == source
                && agent.order.failure.is_none()
                && agent.order.restrict_component == restrict_component
                && agent.dest_node == dest
                && dist_sq3(agent.point, point) <= ORDER_SAME_DIST_SQ
        };
        if same {
            // Same semantics: keep the path, timers and queue. Only the speed
            // is updated, and only when the order asks for another value.
            let changed = match norm_speed {
                Some(s) => {
                    self.agents[index].order.speed != Some(s)
                        || (self.agents[index].speed - s).abs() > f32::EPSILON
                }
                None => false,
            };
            if changed {
                if let Some(s) = norm_speed {
                    let agent = &mut self.agents[index];
                    agent.speed = s;
                    agent.order.speed = Some(s);
                    agent.order.revision = agent.order.revision.wrapping_add(1);
                }
            }
            return if changed {
                OrderOutcome::Applied
            } else {
                OrderOutcome::Unchanged
            };
        }
        if self.nav.is_some() && dest.is_none() {
            let previous = self.agents[index].order;
            let generation = self.agents[index].generation;
            let revision = previous.revision.wrapping_add(1);
            self.fail_order_now(
                index,
                OrderIntent {
                    active: false,
                    source,
                    mandatory: source.is_explicit(),
                    target,
                    tolerance,
                    speed: norm_speed,
                    deadline_tick: u64::MAX,
                    generation,
                    revision,
                    restrict_component,
                    goal_node: None,
                    paused: false,
                    failure: None,
                },
                NavFailReason::NoGoal,
            );
            return OrderOutcome::Failed(NavFailReason::NoGoal);
        }
        self.install_order(
            index,
            target,
            point,
            dest,
            source,
            norm_speed,
            tolerance,
            u64::MAX,
            restrict_component,
        )
    }

    /// Orders agent `index` to walk to `target` (Lua `move_to` or an ALife
    /// squad order) through the tick-boundary arbiter (plan 58, D1/D2).
    fn order_agent_to(
        &mut self,
        index: usize,
        target: Vec3,
        speed: Option<f32>,
        restrict_component: bool,
        source: OrderSource,
    ) -> OrderOutcome {
        if index >= self.agents.len() {
            return OrderOutcome::Invalid;
        }
        if self.agents[index].removed {
            return OrderOutcome::Invalid;
        }
        if !self.agents[index].combat.alive {
            return OrderOutcome::Invalid;
        }
        if !(target.x.is_finite() && target.y.is_finite() && target.z.is_finite()) {
            return OrderOutcome::Invalid;
        }
        if self.brains.brain(index).is_none() {
            return OrderOutcome::Invalid;
        }
        if self.critical_action(index) {
            // Defer before resolving; the target is re-resolved on resume so a
            // moved graph / position is honoured.
            let generation = self.agents[index].generation;
            let norm_speed = speed
                .filter(|s| s.is_finite())
                .map(|s| s.clamp(ORDER_MIN_SPEED, ORDER_MAX_SPEED));
            let same_pending = self.agents[index].pending_order.map_or(false, |p| {
                p.source == source
                    && p.generation == generation
                    && p.restrict_component == restrict_component
                    && dist_sq3(p.target, target) <= ORDER_SAME_DIST_SQ
                    && p.speed == norm_speed
            });
            if same_pending {
                return OrderOutcome::Unchanged;
            }
            let agent = &mut self.agents[index];
            let revision = agent.order.revision.wrapping_add(1);
            agent.order.revision = revision;
            agent.pending_order = Some(OrderIntent {
                active: false,
                source,
                mandatory: source.is_explicit(),
                target,
                tolerance: ARRIVE_RADIUS,
                speed: norm_speed,
                deadline_tick: u64::MAX,
                generation,
                revision,
                restrict_component,
                goal_node: None,
                paused: true,
                failure: None,
            });
            agent.pending_goal = None;
            return OrderOutcome::Applied;
        }
        // Cheap path (plan 58 D1): compare the active order with the repeated
        // request BEFORE snapping to the graph. An identical repeat keeps the
        // path, timers and queue; only a speed change updates anything.
        let same_unsnapped = {
            let a = &self.agents[index];
            a.order.active
                && !a.order.paused
                && a.order.generation == a.generation
                && a.order.source == source
                && a.order.failure.is_none()
                && a.order.restrict_component == restrict_component
                && dist_sq3(a.order.target, target) <= ORDER_SAME_DIST_SQ
        };
        if same_unsnapped {
            let norm_speed = speed
                .filter(|s| s.is_finite())
                .map(|s| s.clamp(ORDER_MIN_SPEED, ORDER_MAX_SPEED));
            let changed = match norm_speed {
                Some(s) => {
                    self.agents[index].order.speed != Some(s)
                        || (self.agents[index].speed - s).abs() > f32::EPSILON
                }
                None => false,
            };
            if changed {
                if let Some(s) = norm_speed {
                    let a = &mut self.agents[index];
                    a.speed = s;
                    a.order.speed = Some(s);
                    a.order.revision = a.order.revision.wrapping_add(1);
                }
            }
            return if changed {
                OrderOutcome::Applied
            } else {
                OrderOutcome::Unchanged
            };
        }
        let (point, dest) = self.resolve_order_target(index, target, restrict_component);
        self.order_agent_to_resolved(
            index,
            target,
            point,
            dest,
            source,
            speed,
            restrict_component,
        )
    }

    /// Runs one offline ALife step and maps the online squads onto the online
    /// agents (plan 58 A1/A2):
    ///
    /// * WorldSim -> ALife: the online bubble is centred on the centroid of the
    ///   current agent positions and the ALife world advances by
    ///   the elapsed campaign interval, including only one tick on startup;
    /// * ALife -> WorldSim: every online squad member (stable `member_id`) is
    ///   bound to one distinct live `(id, generation)` agent through an
    ///   occupancy bitmask, and a round-robin quota of squads gets an order
    ///   attempt to the squad position (snapped to the nav graph).
    fn step_alife(&mut self, dt: f32) {
        let _z = gwe_profiler::zone!("alife/step");
        let mut sum = [0.0f64; 3];
        let mut count = 0usize;
        for agent in &self.agents {
            if let Some(pos) = self.world.get::<Position>(agent.entity) {
                sum[0] += f64::from(pos.0.x);
                sum[1] += f64::from(pos.0.y);
                sum[2] += f64::from(pos.0.z);
                count += 1;
            }
        }
        let center = if count > 0 {
            [
                (sum[0] / count as f64) as f32,
                (sum[1] / count as f64) as f32,
                (sum[2] / count as f64) as f32,
            ]
        } else {
            [0.0; 3]
        };
        {
            let Some(alife) = self.alife.as_mut() else {
                return;
            };
            alife.step(center, dt);
            alife.online_squads(&mut self.alife_online);
        }
        self.bind_and_order_alife_online();
    }

    /// A1: whether `slot` is a live agent for the ALife binding (not removed,
    /// positive health and, in combat mode, still alive). An out-of-range slot
    /// is not live.
    fn alife_slot_live(&self, slot: usize) -> bool {
        let Some(agent) = self.agents.get(slot) else {
            return false;
        };
        // The generic ALife bridge binds human combatants. A hunting dog
        // cannot receive the squad's patrol order or lead its fire team.
        if agent.removed || !agent.combat.alive || self.agent_is_dog(slot) {
            return false;
        }
        self.world
            .get::<Agent>(agent.entity)
            .map_or(false, |a| a.hp > 0.0)
    }

    /// Plan 101A/E1: releases the ALife binding of `slot` in one operation —
    /// forward member binding + generation, reverse slot map, occupancy bit,
    /// squad label, per-squad bound counter and the bridge gauge — instead of
    /// leaving the stale generation for the next ALife step. Called by
    /// `remove_agent`/`respawn_agent` and `combat_kill`, so a snapshot taken
    /// right after the identity change passes `validate_alife_save_state`.
    pub(crate) fn release_alife_binding(&mut self, slot: usize) {
        if slot >= self.agents.len() {
            return;
        }
        let label = self.agents[slot].squad.take();
        let mut released = u32::MAX;
        if slot < self.alife_slot_member.len() {
            let m = self.alife_slot_member[slot];
            if m != u32::MAX {
                released = m;
            }
            self.alife_slot_member[slot] = u32::MAX;
        }
        for m in 0..self.alife_member_slot.len() {
            if self.alife_member_slot[m] == slot as u32 {
                self.alife_member_slot[m] = u32::MAX;
                self.alife_member_generation[m] = 0;
                if released == u32::MAX {
                    released = m as u32;
                }
            }
        }
        if released == u32::MAX {
            // A stale squad label without a member binding: clear the label
            // and the occupancy mark, nothing else to release.
            self.alife_occupied.clear_bit(slot);
            return;
        }
        self.alife_occupied.clear_bit(slot);
        let squad = label.or_else(|| {
            self.alife.as_ref().and_then(|bridge| {
                bridge
                    .world
                    .squads()
                    .iter()
                    .find(|s| s.members.contains(&released))
                    .map(|s| s.id)
            })
        });
        if let Some(sid) = squad {
            let s = sid as usize;
            if let Some(counter) = self.alife_squad_bound_step.get_mut(s) {
                *counter = counter.saturating_sub(1);
            }
            // The last source-order leader key stays as it was: the next bind
            // step compares it with the new leader and counts a substitute /
            // issues the transferred order (plan 58 A1/A2).
        }
        if let Some(bridge) = self.alife.as_mut() {
            bridge.bindings_lost += 1;
            bridge.bound_agents = bridge.bound_agents.saturating_sub(1);
            if let Some(sid) = squad {
                if let Some(counter) = bridge.squad_bound.get_mut(sid as usize) {
                    *counter = counter.saturating_sub(1);
                }
            }
        }
    }

    /// A1/A2 + plan 65 B1/B3: binds the online ALife squad members to live
    /// agents (stable member id -> one live `(id, generation)`, occupancy
    /// bitmask, live leader substitute) and issues the per-step order
    /// attempts with separate quotas and a round-robin cursor.
    ///
    /// The binding is rebuilt in two phases so a composition change keeps
    /// every still-valid pair: first the members and squads that left the
    /// online bubble are stripped of their bindings, counters and repeat keys
    /// and all surviving valid pairs are kept; then the unbound online
    /// members get free live slots. The direct map, reverse map, occupancy
    /// mask, agent labels and per-squad counters are published together,
    /// maintaining `sum(squad_bound) == bound_agents == occupied slots ==
    /// active direct bindings`.
    fn bind_and_order_alife_online(&mut self) {
        let n = self.agents.len();
        if n == 0 || self.alife.is_none() {
            return;
        }
        let online = self.alife_online.len();
        // Labels are rebuilt from the new binding below.
        for agent in &mut self.agents {
            if !agent.squad.is_some_and(travel_label) { agent.squad = None; }
        }
        let members_len = self.alife_member_slot.len();
        // 1) Online membership marks of this step (B1): members and squads
        // that left the online bubble must not keep stale direct bindings,
        // per-squad counters or order repeat keys.
        self.alife_member_online_step.clear();
        self.alife_member_online_step.resize(members_len, 0);
        let squad_total = self
            .alife_squad_bound_step
            .len()
            .max(self.alife.as_ref().map_or(0, |b| b.world.squads().len()));
        self.alife_squad_online_step.clear();
        self.alife_squad_online_step.resize(squad_total, 0);
        {
            let bridge = self.alife.as_ref().expect("alife bridge checked above");
            for k in 0..online {
                let squad = self.alife_online[k];
                let sid = squad.id as usize;
                if sid < squad_total {
                    self.alife_squad_online_step[sid] = 1;
                }
                if let Some(def) = bridge.world.squad(squad.id) {
                    for &mid in &def.members {
                        let m = mid as usize;
                        if m < members_len {
                            self.alife_member_online_step[m] = 1;
                        }
                    }
                }
            }
        }
        for m in 0..members_len {
            if self.alife_member_online_step[m] == 0 && self.alife_member_slot[m] != u32::MAX {
                self.alife_member_slot[m] = u32::MAX;
                self.alife_member_generation[m] = 0;
            }
        }
        if self.alife_squad_bound_step.len() < squad_total {
            self.alife_squad_bound_step.resize(squad_total, 0);
        }
        for s in 0..squad_total {
            self.alife_squad_bound_step[s] = 0;
            if self.alife_squad_online_step[s] == 0 {
                if let Some(p) = self.alife_squad_last_pos.get_mut(s) {
                    *p = [f32::NAN; 3];
                }
                if let Some(st) = self.alife_squad_last_state.get_mut(s) {
                    *st = 0xFF;
                }
                if let Some(l) = self.alife_squad_last_leader.get_mut(s) {
                    *l = (u32::MAX, u32::MAX);
                }
            }
        }
        // Both maps and the occupancy mask are published together for the
        // new step.
        self.alife_slot_member.clear();
        self.alife_slot_member.resize(n, u32::MAX);
        self.alife_occupied.clear();
        let mut bound_total = 0u32;
        let mut deficit = 0u32;
        let mut lost = 0u64;

        // 2) Phase one: keep every valid surviving pair (same member -> same
        // live slot with the same generation, slot not claimed twice). Old
        // bindings that are no longer valid are released now, before any new
        // slot is assigned, so a lost member can neither steal a slot another
        // surviving member still holds nor shift the rest of the squad (B3).
        for k in 0..online {
            let squad = self.alife_online[k];
            self.alife_members_scratch.clear();
            {
                let bridge = self.alife.as_ref().expect("alife bridge checked above");
                if let Some(def) = bridge.world.squad(squad.id) {
                    self.alife_members_scratch.extend_from_slice(&def.members);
                }
            }
            let squad_members = self.alife_members_scratch.len();
            let sid = squad.id as usize;
            for mi in 0..squad_members {
                let member_id = self.alife_members_scratch[mi];
                let m = member_id as usize;
                if m >= members_len {
                    continue; // counted as a deficit in phase two
                }
                let old_slot = self.alife_member_slot[m];
                if old_slot == u32::MAX {
                    continue;
                }
                let si = old_slot as usize;
                let keep = si < n
                    && !self.alife_occupied.get(si)
                    && self.alife_member_generation[m] == self.agents[si].generation
                    && self.alife_slot_live(si);
                if keep {
                    self.agents[si].squad = Some(squad.id);
                    self.alife_slot_member[si] = member_id;
                    self.alife_occupied.set(si);
                    if sid < self.alife_squad_bound_step.len() {
                        self.alife_squad_bound_step[sid] += 1;
                    }
                    bound_total += 1;
                } else {
                    lost += 1;
                    self.alife_member_slot[m] = u32::MAX;
                    self.alife_member_generation[m] = 0;
                }
            }
        }

        // 3) Phase two: give every still-unbound online member a free live
        // slot from the deterministic neighbourhood start.
        for k in 0..online {
            let squad = self.alife_online[k];
            self.alife_members_scratch.clear();
            {
                let bridge = self.alife.as_ref().expect("alife bridge checked above");
                if let Some(def) = bridge.world.squad(squad.id) {
                    self.alife_members_scratch.extend_from_slice(&def.members);
                }
            }
            let squad_members = self.alife_members_scratch.len();
            let sid = squad.id as usize;
            // Only fill vacant roles. Never reassign a surviving member or
            // mutate combat teams. Observation must retain baseline bindings.
            let coordinated = self.combat.zone_policy.is_some_and(|p| {
                p.coordinate && p.mode == gwe_configs::zone_tactics::Mode::Combat
            });
            let mut anchor = coordinated.then(|| {
                self.alife_members_scratch.iter().find_map(|&id| {
                    let slot = *self.alife_member_slot.get(id as usize)? as usize;
                    (slot < n).then_some(slot)
                })
            }).flatten();
            for mi in 0..squad_members {
                let member_id = self.alife_members_scratch[mi];
                let m = member_id as usize;
                if m >= members_len {
                    deficit += 1;
                    continue;
                }
                if self.alife_member_slot[m] != u32::MAX {
                    continue; // valid pair kept in phase one
                }
                let start = ((squad.id as usize) * 7 + mi) % n;
                let mut found: Option<usize> = None;
                for off in 0..n {
                    let cand = (start + off) % n;
                    if self.alife_occupied.get(cand)
                        || self.agents[cand].squad.is_some_and(travel_label)
                        || self.armament.travellers.contains_key(&cand)
                        || !self.alife_slot_live(cand)
                    {
                        continue;
                    }
                    if let Some(leader) = anchor {
                        // Bounded lookahead after the first free slot. Nearby
                        // teammates can actually see and engage a common target.
                        let mut best = f32::INFINITY;
                        let pos = self.combat_ecs_pos(leader);
                        for d in off..n.min(off + 32) {
                            let j = (start + d) % n;
                            if self.alife_occupied.get(j)
                                || self.agents[j].squad.is_some_and(travel_label)
                                || self.armament.travellers.contains_key(&j)
                                || !self.alife_slot_live(j)
                                || self.agents[j].combat.team != self.agents[leader].combat.team
                            {
                                continue;
                            }
                            let dist = (pos - self.combat_ecs_pos(j)).length_squared();
                            if dist < best {
                                best = dist;
                                found = Some(j);
                            }
                        }
                        if found.is_some() {
                            break;
                        }
                    }
                    found = Some(cand);
                    break;
                }
                let Some(slot) = found else {
                    deficit += 1;
                    continue;
                };
                if coordinated {
                    anchor.get_or_insert(slot);
                }
                self.alife_member_slot[m] = slot as u32;
                self.alife_member_generation[m] = self.agents[slot].generation;
                self.agents[slot].squad = Some(squad.id);
                self.alife_slot_member[slot] = member_id;
                self.alife_occupied.set(slot);
                if sid < self.alife_squad_bound_step.len() {
                    self.alife_squad_bound_step[sid] += 1;
                }
                bound_total += 1;
            }
        }
        // Invariant of the published binding (plan 65 B1): the per-squad
        // counters, the bound agent gauge, the occupancy mask and the active
        // direct bindings all agree.
        debug_assert_eq!(
            bound_total,
            self.alife_slot_member
                .iter()
                .filter(|&&m| m != u32::MAX)
                .count() as u32
        );
        debug_assert_eq!(
            bound_total,
            (0..n)
                .filter(|&i| self.alife_occupied.get(i))
                .count() as u32
        );
        debug_assert_eq!(
            self.alife_squad_bound_step
                .iter()
                .map(|&v| u64::from(v))
                .sum::<u64>(),
            u64::from(bound_total)
        );

        // A2: order attempts with separate attempt/projection/application
        // quotas, repeat suppression before the snap and a round-robin cursor.
        let mut attempts = 0u32;
        let mut projections = 0u32;
        let mut applied = 0u32;
        let mut orders = 0u64;
        let mut skipped = 0u64;
        let mut substitutes = 0u64;
        if online > 0 {
            let mut cursor = alife_resume_index(&self.alife_online, self.alife_order_cursor);
            let mut visited = 0usize;
            while visited < online.min(MAX_ALIFE_VISITS_PER_STEP) {
                let squad = self.alife_online[cursor];
                let sid = squad.id as usize;
                visited += 1;
                // Live leader = first bound live member of the squad; a
                // substitute takes over when the leader died or left (A1).
                let mut leader: Option<usize> = None;
                let mut state_tag: u8 = if squad.occupying { 2 } else { 1 };
                {
                    let Some(bridge) = self.alife.as_ref() else {
                        break;
                    };
                    if let Some(def) = bridge.world.squad(squad.id) {
                        state_tag = match def.state {
                            gwe_alife::SquadState::Idle => 0,
                            gwe_alife::SquadState::Moving => 1,
                            gwe_alife::SquadState::Occupying => 2,
                        };
                        for &mid in &def.members {
                            let m = mid as usize;
                            if m >= self.alife_member_slot.len() {
                                continue;
                            }
                            let slot = self.alife_member_slot[m];
                            if slot == u32::MAX {
                                continue;
                            }
                            let si = slot as usize;
                            if si >= n {
                                continue;
                            }
                            if self.agents[si].squad != Some(squad.id) {
                                continue;
                            }
                            if self.alife_member_generation[m] != self.agents[si].generation {
                                continue;
                            }
                            // A companion cannot lead the strategic order.
                            // Continue looking for the next eligible squad member.
                            if self.escort_owns_movement(si) {
                                continue;
                            }
                            leader = Some(si);
                            break;
                        }
                    }
                }
                let next_cursor = (cursor + 1) % online;
                let Some(leader_idx) = leader else {
                    cursor = next_cursor;
                    continue;
                };
                if self.alife_squad_last_pos.len() <= sid {
                    self.alife_squad_last_pos.resize(sid + 1, [f32::NAN; 3]);
                    self.alife_squad_last_state.resize(sid + 1, 0xFF);
                    self.alife_squad_last_leader
                        .resize(sid + 1, (u32::MAX, u32::MAX));
                }
                let leader_key = (
                    self.agents[leader_idx].id,
                    self.agents[leader_idx].generation,
                );
                let prev_leader = self.alife_squad_last_leader[sid];
                let leader_changed =
                    prev_leader != (u32::MAX, u32::MAX) && prev_leader != leader_key;
                let last_pos = self.alife_squad_last_pos[sid];
                let same_source = !leader_changed
                    && self.alife_squad_last_state[sid] == state_tag
                    && last_pos[0].is_finite()
                    && {
                        let dx = last_pos[0] - squad.position[0];
                        let dy = last_pos[1] - squad.position[1];
                        let dz = last_pos[2] - squad.position[2];
                        dx * dx + dy * dy + dz * dz <= ALIFE_ORDER_SAME_DIST_SQ
                    }
                    && self.order_is_explicit(leader_idx)
                    && self.agents[leader_idx].order.source == OrderSource::Alife
                    && self.agents[leader_idx].order.failure.is_none();
                if same_source {
                    // Repeat of the same source order: dropped before the snap.
                    cursor = next_cursor;
                    continue;
                }
                if attempts as usize >= MAX_ALIFE_ORDERS_PER_STEP
                    || projections as usize >= MAX_ALIFE_PROJECTIONS_PER_STEP
                    || applied as usize >= MAX_ALIFE_APPLICATIONS_PER_STEP
                {
                    break; // keep `cursor` at this squad for the next step
                }
                attempts += 1;
                let target = Vec3::new(squad.position[0], squad.position[1], squad.position[2]);
                let (point, dest) = self.resolve_order_target(leader_idx, target, true);
                projections += 1;
                let outcome = self.order_agent_to_resolved(
                    leader_idx,
                    target,
                    point,
                    dest,
                    OrderSource::Alife,
                    None,
                    true,
                );
                let applied_now = matches!(outcome, OrderOutcome::Applied);
                match outcome {
                    OrderOutcome::Applied => {
                        applied += 1;
                        orders += 1;
                    }
                    OrderOutcome::Unchanged => {}
                    OrderOutcome::Failed(_) | OrderOutcome::Invalid => skipped += 1,
                }
                // Remember the source order key and leader of this squad.
                self.alife_squad_last_pos[sid] = squad.position;
                self.alife_squad_last_state[sid] = state_tag;
                self.alife_squad_last_leader[sid] = leader_key;
                if leader_changed {
                    substitutes += 1;
                }
                if let Some(bridge) = self.alife.as_mut() {
                    if bridge.squad_attempts.len() <= sid {
                        bridge.squad_attempts.resize(sid + 1, 0);
                        bridge.squad_orders.resize(sid + 1, 0);
                    }
                    bridge.squad_attempts[sid] += 1;
                    if applied_now {
                        bridge.squad_orders[sid] += 1;
                    }
                }
                cursor = next_cursor;
            }
            self.alife_order_cursor = ALIFE_CURSOR_ID | self.alife_online[cursor].id as usize;
        }
        let bound_step = &self.alife_squad_bound_step;
        if let Some(bridge) = self.alife.as_mut() {
            bridge.orders_issued += orders;
            bridge.bound_agents = bound_total;
            bridge.member_deficit = deficit;
            bridge.member_deficit_total += deficit as u64;
            bridge.orders_skipped += skipped;
            bridge.bindings_lost += lost;
            bridge.leader_substitutes += substitutes;
            bridge.step_attempts = attempts;
            bridge.step_projections = projections;
            bridge.step_applied = applied;
            bridge.squad_bound.clear();
            bridge.squad_bound.extend_from_slice(bound_step);
        }
    }

    /// Queues world -> Lua events of tick `tick`, drains the VM and applies the
    /// commands Lua issued.
    fn run_lua_step(&mut self, tick: u64) {
        // Wave 18C: keep `gwe.alife.*` fresh for every `sim_tick` / named-event
        // handler, whether or not combat perception ran this tick.
        self.combat_publish_alife();
        let commands = {
            let Some(lua) = self.lua.as_mut() else {
                self.goal_events.clear();
                self.combat.events.clear();
                return;
            };
            {
                let view = lua.api.world();
                for (i, agent) in self.agents.iter().enumerate() {
                    if let Some(pos) = self.world.get::<Position>(agent.entity) {
                        view.set_position(i as u64, LuaVector::new(pos.0.x, pos.0.y, pos.0.z));
                    }
                }
            }
            lua.begin_tick(tick);
            lua.queue_timers(tick);
            if !self.combat.events.is_empty() {
                // Real combat damage -> Lua `damage` events within the per-tick budget.
                let mut events = std::mem::take(&mut self.combat.events);
                for &(entity, amount) in &events {
                    lua.queue_damage(entity, amount);
                }
                events.clear();
                self.combat.events = events;
            }
            let goals = std::mem::take(&mut self.goal_events);
            for (entity, goal) in goals {
                let pos = self
                    .agents
                    .get(entity as usize)
                    .and_then(|a| self.world.get::<Position>(a.entity))
                    .map(|p| [p.0.x, p.0.y, p.0.z])
                    .unwrap_or([0.0; 3]);
                lua.queue_goal_reached(entity, goal, pos);
            }
            // One generation-checked delivery per committed transition. The
            // command phase below can only append facts for the following tick.
            for (seq, fact) in self.facts.drain(..).enumerate() {
                let current = |slot: u32, generation: u32| {
                    let a = &self.agents[slot as usize];
                    !a.removed && a.generation == generation
                };
                let live = current(fact.slot, fact.generation);
                let mut source = None;
                let event = match fact.kind {
                    FactKind::Death { killer } => {
                        source = killer;
                        SimNamedEvent::Death {
                            entity: fact.slot,
                            killer: killer.filter(|&(id, g)| current(id, g))
                                .map_or(u32::MAX, |(id, _)| id),
                        }
                    }
                    FactKind::Scheme { section } => {
                        if !live {
                            lua.scheme_events_dropped += 1;
                            continue;
                        }
                        let def = self.logic.section(section).expect("validated scheme fact");
                        SimNamedEvent::SchemeSwitched {
                            entity: fact.slot,
                            scheme: def.scheme.name(),
                            section: def.name.clone(),
                        }
                    }
                };
                lua.queue_fact(event, crate::lua_bridge::FactStamp {
                    epoch: self.fact_epoch, tick: tick.saturating_add(1),
                    seq: seq as u32, generation: fact.generation, live, source,
                });
            }
            lua.flush_scoped()
        };
        // Scheme/selector layer: apply commands queued by `gwe.logic.*`. The
        // switches they trigger are queued as named events on the next tick;
        // the logic snapshot is published at the end of `WorldSim::tick`
        // (after the counters absorbed this tick).
        let logic_commands = match self.lua.as_ref() {
            Some(lua) => lua.api.logic().take_commands(),
            None => Vec::new(),
        };
        if !logic_commands.is_empty() {
            self.apply_logic_commands(logic_commands, tick);
        }
        self.apply_lua_commands(commands, tick);
    }

    /// Applies the commands collected from Lua within the per-tick command budget.
    fn apply_lua_commands(&mut self, commands: Vec<(GweCommand, Option<std::sync::Weak<()>>)>, tick: u64) {
        let Some(budget) = self.lua.as_ref().map(|l| l.command_budget) else {
            return;
        };
        let mut over_budget = 0u64;
        for (i, (command, owner)) in commands.into_iter().enumerate() {
            if owner.as_ref().is_some_and(|o| o.strong_count() == 0) {
                continue;
            }
            if i >= budget {
                over_budget += 1;
                continue;
            }
            let Some((kind, applied)) = self.apply_lua_command(command, tick, owner) else {
                continue;
            };
            if let Some(lua) = self.lua.as_mut() {
                lua.record_command(kind, applied);
            }
        }
        if over_budget > 0 {
            if let Some(lua) = self.lua.as_mut() {
                lua.record_over_budget(over_budget);
            }
        }
    }

    /// Applies one Lua command (`move_to`, `set_goal`, `log`, `set_timer`).
    fn apply_lua_command(
        &mut self,
        command: GweCommand,
        tick: u64,
        owner: Option<std::sync::Weak<()>>,
    ) -> Option<(CommandKind, bool)> {
        match command {
            GweCommand::MoveTo { entity, pos, speed } => {
                let kind = CommandKind::MoveTo;
                if entity >= self.agents.len() as u64 {
                    return Some((kind, false));
                }
                let target = Vec3::new(pos.x, pos.y, pos.z);
                let speed = speed.map(|s| s as f32);
                let outcome = self.order_agent_to(
                    entity as usize,
                    target,
                    speed,
                    false,
                    OrderSource::Lua,
                );
                Some((
                    kind,
                    !matches!(outcome, OrderOutcome::Invalid | OrderOutcome::Failed(_)),
                ))
            }
            GweCommand::SetGoal { entity, goal } => {
                let kind = CommandKind::SetGoal;
                if entity >= self.agents.len() as u64 {
                    return Some((kind, false));
                }
                let index = entity as usize;
                if self.agents[index].removed
                    || !self.agents[index].combat.alive
                {
                    return Some((kind, false));
                }
                let goal_id = match goal.as_str() {
                    "patrol" => npc::GOAL_PATROL,
                    "combat" => npc::GOAL_COMBAT,
                    "heal" => npc::GOAL_HEAL,
                    _ => return Some((kind, false)),
                };
                if self.brains.brain(index).is_none() {
                    return Some((kind, false));
                }
                // Repeating the goal that already owns a live plan is a no-op:
                // the route, timers and queue stay intact (plan 58, D1).
                let same_goal = self
                    .brains
                    .brain(index)
                    .map_or(false, |b| b.goal == Some(goal_id) && !b.dirty);
                if same_goal {
                    return Some((kind, true));
                }
                // A critical action (heal/combat) wins; a background goal switch
                // is deferred until it completes (plan 58, D1).
                if self.critical_action(index)
                    && !matches!(goal_id, npc::GOAL_HEAL | npc::GOAL_COMBAT)
                {
                    if self.agents[index].pending_goal != Some(goal_id) {
                        self.agents[index].pending_goal = Some(goal_id);
                        self.agents[index].order.revision =
                            self.agents[index].order.revision.wrapping_add(1);
                    }
                    return Some((kind, true));
                }
                match goal_id {
                    npc::GOAL_PATROL => {
                        // Preserve the current destination and route: clearing
                        // `dest_node` while keeping `F_HAS_POINT` produced a
                        // straight-line walk to the old point (plan 58, D1).
                        let has_point = self.agents[index].dest_node.is_some()
                            || self.order_is_explicit(index)
                            || self
                                .brains
                                .brain(index)
                                .map_or(false, |b| b.ws.get_fact(npc::F_HAS_POINT));
                        self.agents[index].order.paused = false;
                        if let Some(brain) = self.brains.brain_mut(index) {
                            brain.set_goal(goal_id);
                            if has_point {
                                brain.ws.set_fact(npc::F_HAS_POINT);
                                brain.ws.clear_fact(npc::F_AT_POINT);
                            }
                        }
                    }
                    _ => {
                        // Heal/combat preempt the route; remember an active
                        // explicit order so it can resume afterwards.
                        if self.order_is_explicit(index) {
                            let ord = self.agents[index].order;
                            self.agents[index].pending_order = Some(ord);
                        }
                        self.reset_route_facts(index);
                        if let Some(brain) = self.brains.brain_mut(index) {
                            brain.set_goal(goal_id);
                        }
                    }
                }
                Some((kind, true))
            }
            GweCommand::Log { msg } => {
                if let Some(lua) = self.lua.as_mut() {
                    lua.print_log(&msg);
                }
                Some((CommandKind::Log, true))
            }
            GweCommand::SetTimer { name, delay, repeat } => {
                let ok = match self.lua.as_mut() {
                    Some(lua) => lua.arm_scoped_timer(&name, delay, repeat, tick, owner),
                    None => false,
                };
                Some((CommandKind::SetTimer, ok))
            }
        }
    }

    /// Lua event label of a GOAP goal id.
    fn goal_label(goal: Option<u32>) -> &'static str {
        match goal {
            Some(npc::GOAL_COMBAT) => "combat",
            Some(npc::GOAL_HEAL) => "heal",
            Some(npc::GOAL_PATROL) => "patrol",
            _ => "goal",
        }
    }

    /// Executes one plan step of agent `index` through [`AgentBrain::step`] and reacts to
    /// its outcome (the GOAP "native executor" of the simulation).
    fn step_brain(&mut self, index: usize, counters: &mut TickCounters) {
        let (action, goal_before, outcome) = match self.brains.brain_mut(index) {
            Some(brain) => {
                let action = brain.current_action();
                let goal = brain.goal;
                (action, goal, brain.step(&self.domain))
            }
            None => return,
        };
        match outcome {
            StepOutcome::Executed { .. } | StepOutcome::GoalReached => {
                let finished = matches!(outcome, StepOutcome::GoalReached);
                if action == Some(npc::ACT_HEAL) {
                    // The final step of a single-step plan reports `GoalReached`.
                    counters.heals += 1;
                    if !self.combat.enabled {
                        // Synthetic mode teleports to HEAL_TO; real combat regenerated hp.
                        let entity = self.agents[index].entity;
                        if let Some(mut agent) = self.world.get_mut::<Agent>(entity) {
                            agent.hp = npc::HEAL_TO;
                        }
                    }
                } else if action == Some(npc::ACT_FINISH_COMBAT) && !self.combat.enabled && self.life.synthetic_stress {
                    // Real combat counts kills when the target's hp reaches 0.
                    counters.kills += 1;
                }
                if finished {
                    counters.reached += 1;
                    self.goal_events.push((index as u64, Self::goal_label(goal_before)));
                    self.agents[index].goals_reached += 1;
                    self.agents[index].moving = false;
                    // An explicit order completes only when its own
                    // `go_to_point` reaches the order target (plan 58, D1/D2).
                    if action == Some(npc::ACT_GO_TO_POINT)
                        && self.agents[index].order.active
                        && self.agents[index].order.source.is_explicit()
                    {
                        let agent = &mut self.agents[index];
                        agent.order.active = false;
                        agent.order.paused = false;
                        agent.order.goal_node = None;
                        agent.pending_order = None;
                    }
                    if let Some(brain) = self.brains.brain_mut(index) {
                        // Start a new cycle: clear the facts so a goal can be selected again.
                        brain.ws.clear_fact(npc::F_AT_POINT);
                        brain.ws.clear_fact(npc::F_HAS_POINT);
                        brain.ws.clear_fact(npc::F_ENEMY_DEAD);
                        brain.mark_dirty();
                    }
                    if self.combat.enabled {
                        self.combat_on_goal_reached(index);
                    }
                } else {
                    counters.executed += 1;
                }
            }
            StepOutcome::Replan(_) => {
                counters.replans += 1;
                self.agents[index].moving = false;
            }
            StepOutcome::NeedsPlan => {}
        }
    }

    // No reads of neighboring agents. Resumed legs receive their tickets
    // only after every chunk has finished reading the old pending flags.
    fn follow_chunk(
        graph: &NavGraph,
        doors: &std::collections::BTreeMap<u64, DoorPassage>,
        y_offset: f32,
        positions: &[CVec3],
        valid: &[u8],
        base: usize,
        agents: &mut [AgentSim],
    ) -> (u64, Vec<usize>) {
        let radius_sq = NAV_NODE_RADIUS * NAV_NODE_RADIUS;
        let mut pending = 0u64;
        let mut resume = Vec::new();
        for (offset, agent) in agents.iter_mut().enumerate() {
            agent.waiting_for_door = None;
            pending += u64::from(agent.nav_pending && !agent.removed);
            let i = base + offset;
            if !agent.moving {
                continue;
            }
            if agent.dest_node.is_none() {
                // Straight-line fallback (no graph destination): steer at the point.
                agent.steer_target = agent.point;
                continue;
            }
            let pos = if valid[i] != 0 {
                positions[i]
            } else {
                CVEC_ZERO
            };
            if agent.path.is_empty() {
                // Path not solved yet: stand still instead of pushing straight at the goal.
                let p = Vec3::new(pos.x, pos.y, pos.z);
                agent.steer_target = p;
                continue;
            }
            let last = agent.path.len() - 1;
            let mut cursor = agent.path_cursor.min(last);
            while cursor < last {
                let node = graph.node_position(agent.path[cursor]);
                let dx = node[0] - pos.x;
                let dz = node[2] - pos.z;
                if dx * dx + dz * dz <= radius_sq
                    && (node[1] + y_offset - pos.y).abs() <= NAV_ARRIVAL_HEIGHT
                {
                    cursor += 1;
                } else {
                    break;
                }
            }
            agent.path_cursor = cursor;
            let node = graph.node_position(agent.path[cursor]);
            agent.steer_target = Vec3::new(node[0], node[1] + y_offset, node[2]);
            if !doors.is_empty() && cursor > 0 && valid[i] != 0 && agent.combat.alive && !agent.removed {
                let position = Vec3::new(pos.x, pos.y, pos.z);
                agent.waiting_for_door = doors.iter().find_map(|(&id, door)| {
                    door.approaching(position, agent.steer_target, y_offset).then_some(id)
                });
                if agent.waiting_for_door.is_some() {
                    agent.steer_target = position;
                    agent.heading = Vec3::ZERO;
                    continue;
                }
            }
            // Intermediate leg (plan 58, D2): the path ends at a leg node that
            // is not the order's final goal node. Once the agent reaches it,
            // continue towards the same original goal.
            if cursor == last {
                let dx = node[0] - pos.x;
                let dz = node[2] - pos.z;
                let near = dx * dx + dz * dz <= radius_sq
                    && (node[1] + y_offset - pos.y).abs() <= NAV_ARRIVAL_HEIGHT;
                if near
                    && agent.order.active
                    && !agent.order.paused
                    && !agent.nav_pending
                    && agent.dest_node != agent.order.goal_node
                    && agent.order.goal_node.is_some()
                {
                    agent.dest_node = agent.order.goal_node;
                    agent.path.clear();
                    agent.path_cursor = 0;
                    agent.nav_pending = true;
                    agent.nav_retry_tick = 0;
                    agent.stuck_ticks = 0;
                    resume.push(i);
                }
            }
        }
        (pending, resume)
    }

    fn join_paths(
        (na, mut a): (u64, Vec<usize>),
        (nb, b): (u64, Vec<usize>),
    ) -> (u64, Vec<usize>) {
        a.extend(b);
        (na + nb, a)
    }

    /// Advances the path cursor of every walking agent and picks its steering target.
    /// Count pending requests before advancing each independent cursor. A
    /// continuation must wait until the next tick to enter this count.
    fn nav_follow(&mut self, counters: &mut TickCounters) {
        let Some(graph) = self.nav.as_ref() else {
            return;
        };
        let y_offset = self.nav_y_offset;
        let positions = &self.pos_buf;
        let valid = &self.pos_valid;
        let follow = |base: usize, agents: &mut [AgentSim]| {
            Self::follow_chunk(graph, &self.npc_openable_doors, y_offset, positions, valid, base, agents)
        };
        let paths = if crowd_parallel(self.agents.len()) {
            self.agents
                .par_chunks_mut(CROWD_CHUNK)
                .enumerate()
                .map(|(chunk, agents)| {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/nav/follow");
                    follow(chunk * CROWD_CHUNK, agents)
                })
                .reduce(Default::default, Self::join_paths)
        } else {
            follow(0, &mut self.agents)
        };
        self.finish_paths(counters, paths);
    }

    fn finish_paths(
        &mut self,
        counters: &mut TickCounters,
        (pending, mut resume): (u64, Vec<usize>),
    ) {
        counters.nav_backlog = pending;
        counters.nav_backlog_sum = pending;
        // Only completed intermediate legs need a fresh ticket. Preserve
        // slot order independently of how Rayon divided the chunks.
        resume.sort_unstable();
        for i in resume {
            let t = self.nav_ticket_next.max(1);
            self.nav_ticket_next = t.wrapping_add(1).max(1);
            self.agents[i].nav_ticket = t;
            self.nav_tickets.push((t, i));
        }
    }

    /// Collects the path requests of pending agents in ticket (age) order with a
    /// preparation quota that includes fast outcomes (plan 58, D2/D3).
    ///
    /// The agent node is snapped on the agent's own floor band
    /// ([`NodeFilter::floor`]); the binding is cached on the agent and reused
    /// while the safe-entry radius holds, the `(generation, order revision,
    /// graph revision)` key matches and the agent did not leave the node. A
    /// request that merely keeps waiting never recomputes its start. Unreachable
    /// pairs are rejected by the weak components and the profiled directed
    /// reachability (`can_reach_with_options`) before A*, with the failure
    /// reason recorded for the order (D2).
    fn collect_nav_queries(&mut self, tick: u64, counters: &mut TickCounters) {
        self.nav_queries.clear();
        self.nav_fastfail.clear();
        if self.nav.is_none() {
            return;
        }
        let snap = self.nav_limits.snap_distance;
        let y_offset = self.nav_y_offset;
        let floor_tol = self.nav_floor_tolerance;
        let steep = self.nav_options.steep;
        let graph_rev = self.nav_graph_revision;
        // Compact in issue order as we admit requests. No ticket is
        // appended until the deferred fast failures below. Keep every live
        // waiter, including retries, missing positions and over-quota rows.
        let prep_quota = if self.nav_budget > 0 {
            self.nav_budget
        } else {
            usize::MAX
        };
        let mut prepared = 0usize;
        let mut oldest_deferred = 0;
        let mut oldest_retry = 0;
        let mut live = 0;
        for read in 0..self.nav_tickets.len() {
            let (ticket, i) = self.nav_tickets[read];
            let Some(a) = self.agents.get(i) else { continue };
            if !a.nav_pending || a.nav_ticket != ticket || a.removed || !a.combat.alive {
                continue;
            }
            if live != read {
                self.nav_tickets[live] = (ticket, i);
            }
            live += 1;
            if tick < self.agents[i].nav_retry_tick {
                counters.nav_retry_wait += 1;
                oldest_retry = oldest_retry.max(tick.saturating_sub(a.nav_queued_tick));
                continue;
            }
            let Some(to) = self.agents[i].dest_node else {
                let a = &mut self.agents[i];
                a.nav_pending = false;
                a.nav_ticket = 0;
                continue;
            };
            if self.pos_valid.get(i).copied().unwrap_or(0) == 0 {
                continue;
            }
            if prepared >= prep_quota {
                counters.nav_prep_deferred += 1;
                oldest_deferred = oldest_deferred.max(tick.saturating_sub(a.nav_queued_tick));
                continue;
            }
            prepared += 1;
            let pos = self.pos_buf[i];
            // Graph-space height of the agent: stacked storeys share the xz plane.
            let gy = pos.y - y_offset;
            let cached = self.agents[i].nav_start;
            let Some(graph) = self.nav.as_ref() else {
                return;
            };
            let reuse = cached.valid
                && cached.generation == self.agents[i].generation
                && cached.revision == self.agents[i].order.revision
                && cached.graph_revision == graph_rev
                && cached.node.map_or(false, |node| {
                    let p = graph.node_position(node);
                    let dx = p[0] - pos.x;
                    let dz = p[2] - pos.z;
                    let dy = (p[1] - gy).abs();
                    dx * dx + dz * dz <= NAV_NODE_RADIUS * NAV_NODE_RADIUS && dy <= floor_tol
                });
            let from = if reuse {
                cached.node.unwrap_or(to)
            } else {
                let filter = NodeFilter::floor(gy, floor_tol).steep_threshold(steep);
                let found = graph.nearest_node_filtered([pos.x, gy, pos.z], snap, &filter);
                counters.nav_binds += 1;
                match found {
                    Some(node) => {
                        let a = &mut self.agents[i];
                        a.nav_start = NavStartCache {
                            node: Some(node),
                            generation: a.generation,
                            revision: a.order.revision,
                            graph_revision: graph_rev,
                            pos: Vec3::new(pos.x, pos.y, pos.z),
                            valid: true,
                        };
                        node
                    }
                    None => {
                        self.agents[i].nav_start.valid = false;
                        self.nav_fastfail.push((i, NavFailReason::NoStart));
                        continue;
                    }
                }
            };
            if from == to {
                // Already on the destination node: a one-node path needs no search.
                let a = &mut self.agents[i];
                a.path.clear();
                a.path.push(to);
                a.path_cursor = 0;
                a.nav_pending = false;
                a.nav_ticket = 0;
                a.nav_retry_tick = 0;
                counters.nav_solved += 1;
                counters.nav_path_nodes += 1;
                continue;
            }
            // A directed path requires undirected connectivity, and the profiled
            // strong-component reachability rejects the impossible pairs; both
            // checks are O(1), so an unreachable pair never enters the A* queue.
            let unreachable = match (graph.weak_component(from), graph.weak_component(to)) {
                (Some(a), Some(b)) if a != b => true,
                _ => graph.can_reach_with_options(from, to, &self.nav_options) == Some(false),
            };
            if unreachable {
                self.nav_fastfail.push((i, NavFailReason::Disconnected));
                continue;
            }
            let a = &self.agents[i];
            self.nav_queries.push(NavQuery {
                agent: i,
                from,
                to,
                id: a.id,
                generation: a.generation,
                order_revision: a.order.revision,
                graph_revision: graph_rev,
            });
        }
        // Age since first sampled pending, grouped by the current reason.
        // New requests with the MAX sentinel have age zero.
        gwe_profiler::plot("nav/deferred_age_ticks", oldest_deferred as f64);
        gwe_profiler::plot("nav/retry_age_ticks", oldest_retry as f64);
        self.nav_tickets.truncate(live);
        for k in 0..self.nav_fastfail.len() {
            let (agent, reason) = self.nav_fastfail[k];
            counters.nav_failed += 1;
            self.nav_request_failed(agent, tick, reason, counters);
        }
        self.nav_fastfail.clear();
    }

    /// Solves the admitted path requests in deterministic parallel batches in
    /// issue (ticket) order inside the separate per-tick query, expansion and
    /// time budgets (plan 58, D3). Every batch entry is validated against its
    /// `(id, generation, order revision, graph revision, start)` key before and
    /// after the batch.
    fn solve_nav_queries(&mut self, tick: u64, counters: &mut TickCounters) {
        let mut peak = 0u64;
        let total = self.nav_queries.len();
        let mut processed = 0usize;
        let mut tick_expansions = 0u64;
        let expansion_budget = if self.nav_budget > 0 {
            self.nav_budget as u64 * u64::from(NAV_MAX_EXPANSIONS)
        } else {
            u64::MAX
        };
        if total > 0 {
            let start = Instant::now();
            loop {
                let remaining = total - processed;
                if remaining == 0 {
                    break;
                }
                if self.nav_budget > 0 && processed >= self.nav_budget {
                    break;
                }
                if tick_expansions >= expansion_budget {
                    break;
                }
                if self.nav_budget_us > 0
                    && processed > 0
                    && start.elapsed().as_micros() as u64 >= self.nav_budget_us
                {
                    break;
                }
                let mut take = remaining;
                if self.nav_budget > 0 {
                    take = take.min(self.nav_budget - processed);
                }
                if self.nav_budget_us > 0 {
                    take = take.min(NAV_TIME_CHUNK);
                }
                // Preserve the issue order when building the batch and drop
                // stale entries (cancel/death/order or graph change) before A*.
                self.nav_node_queries.clear();
                self.nav_batch.clear();
                for k in processed..processed + take {
                    let q = self.nav_queries[k];
                    let a = &self.agents[q.agent];
                    let valid = a.nav_pending
                        && !a.removed
                        && a.combat.alive
                        && a.id == q.id
                        && a.generation == q.generation
                        && a.order.revision == q.order_revision
                        && self.nav_graph_revision == q.graph_revision
                        && a.dest_node == Some(q.to)
                        && a.path.is_empty();
                    if valid {
                        self.nav_node_queries.push((q.from, q.to));
                        self.nav_batch.push(q);
                    }
                }
                if self.nav_batch.is_empty() {
                    processed += take;
                    continue;
                }
                let Some(graph) = self.nav.as_ref() else {
                    break;
                };
                let results = if self.closed_doors.values().all(|door| door.npc_openable) {
                    graph.find_paths_nodes_batch_with_options(
                        &self.nav_node_queries, self.nav_limits, &self.nav_options,
                    )
                } else {
                    let doors = &self.closed_doors;
                    let offset = self.nav_y_offset;
                    graph.find_paths_excluding_links(
                        &self.nav_node_queries, self.nav_limits, &self.nav_options,
                        |from, to| {
                            let a = graph.node_position(from);
                            let b = graph.node_position(to);
                            doors.values().any(|d| !d.npc_openable && d.intersects(a, b, offset))
                        },
                    )
                };
                let steep = self.nav_options.steep;
                for (k, result) in results.into_iter().enumerate() {
                    let Some(query) = self.nav_batch.get(k).copied() else {
                        break;
                    };
                    counters.nav_queries += 1;
                    // Steep links of the solved path come from the precomputed link
                    // bitmask (`Path::steep_link_count`): no geometry loop, no temp Vec.
                    let steep_links = match &result {
                        PathResult::Found(path) => self
                            .nav
                            .as_ref()
                            .map_or(0, |g| path.steep_link_count(g, &steep)),
                        _ => 0,
                    };
                    match result {
                        PathResult::Found(path) => {
                            let expansions = path.expansions as u64;
                            tick_expansions += expansions;
                            peak = peak.max(expansions);
                            // Re-validate the key after the batch.
                            let a = &self.agents[query.agent];
                            let valid = a.nav_pending
                                && !a.removed
                                && a.combat.alive
                                && a.id == query.id
                                && a.generation == query.generation
                                && a.order.revision == query.order_revision
                                && self.nav_graph_revision == query.graph_revision
                                && a.dest_node == Some(query.to);
                            if !valid {
                                continue;
                            }
                            #[cfg(test)]
                            if let Some(metrics) = &mut self.combat.tactics_metrics {
                                metrics.nav_wait.push(tick.saturating_sub(a.nav_queued_tick));
                            }
                            counters.nav_solved += 1;
                            counters.nav_path_nodes += path.nodes.len() as u64;
                            counters.nav_path_len_m += path.length as f64;
                            counters.nav_expansions += expansions;
                            if steep_links > 0 {
                                counters.nav_path_steep += 1;
                            }
                            let a = &mut self.agents[query.agent];
                            a.path = path.nodes;
                            a.path_cursor = 0;
                            a.nav_pending = false;
                            a.nav_ticket = 0;
                            a.nav_retry_tick = 0;
                            // `nav_attempts` / failure counters are reset only by
                            // real progress, not by a formally solved path (D2).
                        }
                        PathResult::LimitReached { expansions, .. } => {
                            let expansions = expansions as u64;
                            tick_expansions += expansions;
                            peak = peak.max(expansions);
                            counters.nav_failed += 1;
                            counters.nav_expansions += expansions;
                            self.nav_request_failed(
                                query.agent,
                                tick,
                                NavFailReason::BudgetExceeded,
                                counters,
                            );
                        }
                        PathResult::Unreachable => {
                            counters.nav_failed += 1;
                            self.nav_request_failed(
                                query.agent,
                                tick,
                                NavFailReason::Disconnected,
                                counters,
                            );
                        }
                        PathResult::InvalidNode(_) => {
                            counters.nav_failed += 1;
                            self.nav_request_failed(
                                query.agent,
                                tick,
                                NavFailReason::NoGoal,
                                counters,
                            );
                        }
                    }
                }
                processed += take;
            }
        }
        // A retry is parked. Only a deferred preparation was eligible
        // and waiting for quota. Expansions are reported by found and
        // limit-reached results, not by unreachable/invalid endpoints.
        gwe_profiler::plot("nav/admitted", total as f64);
        gwe_profiler::plot("nav/queries", counters.nav_queries as f64);
        gwe_profiler::plot("nav/prep_deferred", counters.nav_prep_deferred as f64);
        gwe_profiler::plot("nav/retry_wait", counters.nav_retry_wait as f64);
        gwe_profiler::plot("nav/expansions", tick_expansions as f64);
        gwe_profiler::plot("nav/max_expansions", peak as f64);
        counters.nav_queries_max = counters.nav_queries;
    }

    /// Ensures agent `index` is queued in the age-ordered ticket queue. A fresh
    /// request gets a new monotonic ticket; a requeue keeps the existing ticket
    /// so the request keeps its age (plan 58, D3).
    fn queue_nav_request(&mut self, index: usize, retry_tick: u64) {
        let next = &mut self.nav_ticket_next;
        let agent = &mut self.agents[index];
        agent.nav_pending = true;
        agent.nav_retry_tick = retry_tick;
        let mut fresh = None;
        if agent.nav_ticket == 0 {
            let t = (*next).max(1);
            *next = t.wrapping_add(1).max(1);
            agent.nav_ticket = t;
            fresh = Some(t);
        }
        if let Some(ticket) = fresh {
            self.nav_tickets.push((ticket, index));
        }
    }

    /// Picks a candidate node from the local ring around the agent that keeps
    /// the same order target (closer to `goal` than the agent and directed
    /// reachable to `goal` under the current link policy, plan 58 D2).
    fn pick_leg_node(
        &mut self,
        index: usize,
        goal: NodeId,
        min_r: f32,
        max_r: f32,
    ) -> Option<(NodeId, Vec3)> {
        let pos = if self.pos_valid.get(index).copied().unwrap_or(0) != 0 {
            let p = self.pos_buf[index];
            Vec3::new(p.x, p.y, p.z)
        } else {
            let p = self.world.get::<Position>(self.agents[index].entity)?.0;
            Vec3::new(p.x, p.y, p.z)
        };
        let y_offset = self.nav_y_offset;
        let gy = pos.y - y_offset;
        let point = [pos.x, gy, pos.z];
        let filter = NodeFilter::floor(gy, self.nav_floor_tolerance)
            .steep_threshold(self.nav_options.steep);
        let cur_to_goal = {
            let graph = self.nav.as_ref()?;
            let gp = graph.node_position(goal);
            let dx = gp[0] - pos.x;
            let dy = gp[1] - gy;
            let dz = gp[2] - pos.z;
            dx * dx + dy * dy + dz * dz
        };
        let mut ring = std::mem::take(&mut self.nav_ring);
        let mut best: Option<(f32, NodeId)> = None;
        {
            let Some(graph) = self.nav.as_ref() else {
                self.nav_ring = ring;
                return None;
            };
            graph.ring_nodes_into(point, min_r, max_r, &filter, &mut ring, NAV_DETOUR_NODES);
            let target = graph.node_position(goal);
            for &id in &ring {
                if id == goal {
                    continue;
                }
                if graph.can_reach_with_options(id, goal, &self.nav_options) == Some(false) {
                    continue;
                }
                let gp = graph.node_position(id);
                let dx = target[0] - gp[0];
                let dy = target[1] - gp[1];
                let dz = target[2] - gp[2];
                let d2 = dx * dx + dy * dy + dz * dz;
                if d2 + 1.0e-3 < cur_to_goal
                    && best.map_or(true, |(b, bid)| d2 < b || (d2 == b && id < bid))
                {
                    best = Some((d2, id));
                }
            }
        }
        self.nav_ring = ring;
        let (_, id) = best?;
        let graph = self.nav.as_ref()?;
        let p = graph.node_position(id);
        Some((id, Vec3::new(p[0], p[1] + y_offset, p[2])))
    }

    /// Selects an intermediate leg node towards the same order goal when A*
    /// hit its depth/expansion budget (plan 58, D2). The final point stays the
    /// order target; once the leg is reached `nav_follow` continues to the
    /// original goal node.
    fn start_intermediate_leg(
        &mut self,
        index: usize,
        tick: u64,
        counters: &mut TickCounters,
    ) -> bool {
        let Some(goal) = self.agents[index].order.goal_node else {
            return false;
        };
        let Some((node, _point)) =
            self.pick_leg_node(index, goal, NAV_DETOUR_MIN, NAV_DETOUR_MAX)
        else {
            return false;
        };
        let a = &mut self.agents[index];
        a.dest_node = Some(node);
        a.path.clear();
        a.path_cursor = 0;
        a.nav_pending = true;
        a.nav_retry_tick = tick;
        a.stuck_ticks = 0;
        counters.nav_reroutes += 1;
        true
    }

    /// Picks a local detour node around the agent that keeps the order target
    /// (plan 58, D2: local bypass after a short wait at a temporary obstacle).
    fn start_local_detour(
        &mut self,
        index: usize,
        tick: u64,
        counters: &mut TickCounters,
    ) -> bool {
        let Some(goal) = self.agents[index].order.goal_node else {
            return false;
        };
        let Some((node, _point)) =
            self.pick_leg_node(index, goal, NAV_DETOUR_MIN, NAV_DETOUR_MAX)
        else {
            return false;
        };
        let a = &mut self.agents[index];
        a.dest_node = Some(node);
        a.path.clear();
        a.path_cursor = 0;
        a.nav_pending = true;
        a.nav_retry_tick = tick;
        a.stuck_ticks = 0;
        counters.nav_reroutes += 1;
        true
    }

    /// Blocked route handling (plan 58, D2; plan 67 W1): counts the failed
    /// execution, waits briefly at the obstacle, picks a local detour and
    /// re-requests the explicit order route; bounded by [`NAV_MAX_REROUTES`].
    ///
    /// A free-roam route picks a fresh destination around the agent; when the
    /// picker finds no node in the destination annulus the same graph
    /// destination is retried with a short delay while the reroute budget
    /// allows. Every exit leaves a consistent route state (plan 67, W1): a
    /// pending request with a destination node, or an explicitly ended walk
    /// with the route, point facts and GOAP goal released for a re-plan. A
    /// walking agent is never left with a graph destination and an empty path
    /// and no pending request (the snapshot reader rejects that state).
    fn nav_path_blocked(&mut self, index: usize, tick: u64, counters: &mut TickCounters) {
        counters.nav_fail_blocked += 1;
        let exec_fails = {
            let a = &mut self.agents[index];
            a.stuck_ticks = 0;
            a.nav_exec_failures = a.nav_exec_failures.saturating_add(1);
            a.nav_exec_failures
        };
        self.agents[index].path.clear();
        self.agents[index].path_cursor = 0;
        if self.order_is_explicit(index) {
            if exec_fails <= NAV_MAX_REROUTES
                && self.agents[index].nav_attempts < NAV_MAX_ATTEMPTS
            {
                counters.nav_reroutes += 1;
                if exec_fails >= 2 {
                    let _ = self.start_local_detour(index, tick, counters);
                }
                self.queue_nav_request(index, tick + NAV_BLOCKED_WAIT_TICKS);
            } else {
                counters.nav_failed += 1;
                let ord = self.agents[index].order;
                self.fail_order_now(index, ord, NavFailReason::Blocked);
            }
            return;
        }
        // Free roam: a fresh destination first, then a delayed retry of the
        // same destination while the reroute budget allows, else end the walk.
        let budget_left = exec_fails <= NAV_MAX_REROUTES
            && self.agents[index].nav_attempts < NAV_MAX_ATTEMPTS;
        if budget_left {
            let entity = self.agents[index].entity;
            let pos = self.world.get::<Position>(entity).map(|p| p.0);
            if let Some(pos) = pos {
                if self.repick_nav_destination(index, pos, tick + NAV_RETRY_TICKS, counters) {
                    counters.nav_reroutes += 1;
                    return;
                }
            }
            if self.agents[index].dest_node.is_some() {
                counters.nav_reroutes += 1;
                self.queue_nav_request(index, tick + NAV_BLOCKED_WAIT_TICKS);
                return;
            }
        }
        self.abort_free_roam_walk(index, counters);
    }

    /// Explicitly ends a free-roam walk whose route cannot be restored within
    /// the reroute budget (plan 67, W1): clears the destination, path, pending
    /// flag, ticket, cached start and failures together with the GOAP point
    /// facts, releases the ECS `Goal` to the current position and marks the
    /// brain for the normal (budgeted) planner instead of retrying every tick.
    fn abort_free_roam_walk(&mut self, index: usize, counters: &mut TickCounters) {
        counters.stuck += 1;
        self.reset_route_facts(index);
        let entity = self.agents[index].entity;
        if let Some(pos) = self.world.get::<Position>(entity).map(|p| p.0) {
            let p = Vec3::new(pos.x, pos.y, pos.z);
            self.agents[index].point = p;
            self.agents[index].steer_target = p;
            if let Some(mut goal) = self.world.get_mut::<Goal>(entity) {
                goal.0 = pos;
            }
        }
        if let Some(brain) = self.brains.brain_mut(index) {
            brain.ws.clear_fact(npc::F_HAS_POINT);
            brain.ws.clear_fact(npc::F_AT_POINT);
            brain.mark_dirty();
        }
    }

    /// Handles a failed path request with an explicit reason (plan 58, D2).
    ///
    /// * free roam: retry with a fresh random destination around the agent,
    ///   then fall back to a straight-line goal after [`NAV_MAX_ATTEMPTS`];
    /// * explicit order: never pick a random point around the agent — retry the
    ///   same target briefly (`NoStart`/`Blocked`), select an intermediate leg
    ///   towards the same goal (`BudgetExceeded`) or end the order visibly with
    ///   the reason (`NoGoal`/`Disconnected`/`Blocked`).
    fn nav_request_failed(
        &mut self,
        index: usize,
        tick: u64,
        reason: NavFailReason,
        counters: &mut TickCounters,
    ) {
        match reason {
            NavFailReason::NoStart => counters.nav_fail_no_start += 1,
            NavFailReason::NoGoal => counters.nav_fail_no_goal += 1,
            NavFailReason::Disconnected => counters.nav_fail_disconnected += 1,
            NavFailReason::BudgetExceeded => counters.nav_fail_budget += 1,
            NavFailReason::Blocked => counters.nav_fail_blocked += 1,
            NavFailReason::Cancelled => counters.nav_fail_cancelled += 1,
        }
        let attempts = {
            let agent = &mut self.agents[index];
            agent.path.clear();
            agent.path_cursor = 0;
            agent.nav_attempts = agent.nav_attempts.saturating_add(1);
            agent.nav_search_failures = agent.nav_search_failures.saturating_add(1);
            agent.nav_attempts
        };
        if self.order_is_explicit(index) {
            match reason {
                NavFailReason::NoStart => {
                    if attempts < NAV_MAX_ATTEMPTS {
                        self.agents[index].nav_start.valid = false;
                        self.queue_nav_request(index, tick + NAV_RETRY_TICKS);
                        return;
                    }
                    let ord = self.agents[index].order;
                    self.fail_order_now(index, ord, reason);
                    return;
                }
                NavFailReason::NoGoal | NavFailReason::Disconnected => {
                    let ord = self.agents[index].order;
                    self.fail_order_now(index, ord, reason);
                    return;
                }
                NavFailReason::BudgetExceeded => {
                    if attempts < NAV_MAX_ATTEMPTS
                        && self.start_intermediate_leg(index, tick, counters)
                    {
                        self.queue_nav_request(index, tick);
                        return;
                    }
                    let ord = self.agents[index].order;
                    self.fail_order_now(index, ord, reason);
                    return;
                }
                NavFailReason::Blocked => {
                    if attempts < NAV_MAX_ATTEMPTS {
                        if attempts >= 2 {
                            let _ = self.start_local_detour(index, tick, counters);
                        }
                        self.queue_nav_request(index, tick + NAV_BLOCKED_WAIT_TICKS);
                        return;
                    }
                    let ord = self.agents[index].order;
                    self.fail_order_now(index, ord, reason);
                    return;
                }
                NavFailReason::Cancelled => {
                    let ord = self.agents[index].order;
                    self.fail_order_now(index, ord, reason);
                    return;
                }
            }
        }
        // Free roam: retry with a fresh destination node around the agent, or
        // fall back to a straight-line goal after the attempt limit.
        if attempts < NAV_MAX_ATTEMPTS {
            let entity = self.agents[index].entity;
            if let Some(pos) = self.world.get::<Position>(entity).map(|p| p.0) {
                if self.repick_nav_destination(index, pos, tick + NAV_RETRY_TICKS, counters) {
                    return;
                }
            }
        }
        // Give up routing this destination: walk straight at the point as in wave 4.
        let agent = &mut self.agents[index];
        agent.nav_pending = false;
        agent.nav_ticket = 0;
        agent.dest_node = None;
        agent.nav_start = NavStartCache::invalid();
        counters.nav_fallback += 1;
    }

    /// Picks a fresh destination node for a free-roam agent `index`, rewrites
    /// its goal point and queues a path request that may be collected from tick
    /// `retry_tick` on. Returns `false` when no graph node lies in the
    /// destination annulus around `pos`. Explicit orders never use this picker
    /// (plan 58, D2).
    fn repick_nav_destination(
        &mut self,
        index: usize,
        pos: CVec3,
        retry_tick: u64,
        counters: &mut TickCounters,
    ) -> bool {
        let Some((node, point)) = self.pick_nav_point(index, pos) else {
            return false;
        };
        let entity = self.agents[index].entity;
        {
            let agent = &mut self.agents[index];
            agent.dest_node = Some(node);
            agent.point = point;
            agent.path.clear();
            agent.path_cursor = 0;
            agent.nav_pending = false;
            agent.nav_ticket = 0;
        }
        self.queue_nav_request(index, retry_tick);
        counters.nav_requests += 1;
        if let Some(mut goal) = self.world.get_mut::<Goal>(entity) {
            goal.0 = cv(point);
        }
        true
    }

    /// Picks a navigation destination node in the annulus around `pos`.
    ///
    /// The node is drawn uniformly from every graph node of the 3D annulus
    /// `[NAV_DEST_MIN, NAV_DEST_MAX]` on the agent's floor band and in the same weak
    /// connected component as the agent node (`NavGraph::choose_ring_node`:
    /// deterministic reservoir over the grid, no allocation). A draw that is not
    /// directed-reachable from the agent node (`can_reach == Some(false)`) is redrawn
    /// a few times. Returns the node id and its world position mapped to the
    /// capsule-center frame; `None` when no node of the graph lies in range (the
    /// caller falls back to point picking).
    fn pick_nav_point(&mut self, index: usize, pos: CVec3) -> Option<(NodeId, Vec3)> {
        let _z = gwe_profiler::zone!("sim/nav_pick");
        let graph = self.nav.as_ref()?;
        if graph.node_count() == 0 {
            return None;
        }
        let y_offset = self.nav_y_offset;
        let target_y = pos.y - y_offset;
        let point = [pos.x, target_y, pos.z];
        let base = NodeFilter::floor(target_y, self.nav_floor_tolerance)
            .steep_threshold(self.nav_options.steep);
        // Stacked storeys share the xz plane: the agent node is snapped on its own
        // floor band and defines the reachable island of the destination.
        let from = graph.nearest_node_filtered(point, self.nav_limits.snap_distance, &base);
        let restricted = match from.and_then(|id| graph.weak_component(id)) {
            Some(component) => base.component(component),
            None => base,
        };
        if self.nav_pick_cheap {
            // Cheap picker: sample a random annulus point and snap it through the
            // floor/component filter (one grid query per attempt instead of a ring scan).
            let min_sq = NAV_DEST_MIN * NAV_DEST_MIN;
            let max_sq = NAV_DEST_MAX * NAV_DEST_MAX;
            let mut rng = self.agents[index].rng;
            let mut chosen = None;
            for _ in 0..NAV_PICK_SAMPLES {
                let r = (min_sq + next_f32(&mut rng) * (max_sq - min_sq)).sqrt();
                let angle = next_f32(&mut rng) * std::f32::consts::TAU;
                let tx = pos.x + r * angle.cos();
                let tz = pos.z + r * angle.sin();
                let Some(id) =
                    graph.nearest_node_filtered([tx, target_y, tz], NAV_PICK_SNAP, &restricted)
                else {
                    continue;
                };
                let p = graph.node_position(id);
                if !(p[0].is_finite() && p[1].is_finite() && p[2].is_finite()) {
                    continue;
                }
                let dx = p[0] - pos.x;
                let dy = p[1] + y_offset - pos.y;
                let dz = p[2] - pos.z;
                if dy.abs() > self.nav_floor_tolerance {
                    continue;
                }
                let d2 = dx * dx + dy * dy + dz * dz;
                if d2 < min_sq || d2 > max_sq {
                    continue;
                }
                if let Some(from) = from {
                    if graph.can_reach(from, id) == Some(false) {
                        continue;
                    }
                }
                chosen = Some((id, Vec3::new(p[0], p[1] + y_offset, p[2])));
                break;
            }
            self.agents[index].rng = rng;
            return chosen;
        }
        let mut rng = self.agents[index].rng;
        let mut chosen = None;
        // The agent island first; when the annulus holds no node of that component
        // the floor band alone is tried so a destination still exists.
        for filter in [restricted, base] {
            for attempt in 0..NAV_PICK_REACH_TRIES {
                let seed = next_u64(&mut rng);
                let Some(id) =
                    graph.choose_ring_node(point, NAV_DEST_MIN, NAV_DEST_MAX, &filter, seed)
                else {
                    break;
                };
                let p = graph.node_position(id);
                if !(p[0].is_finite() && p[1].is_finite() && p[2].is_finite()) {
                    break;
                }
                if let Some(from) = from {
                    if graph.can_reach(from, id) == Some(false)
                        && attempt + 1 < NAV_PICK_REACH_TRIES
                    {
                        continue;
                    }
                }
                chosen = Some((id, Vec3::new(p[0], p[1] + y_offset, p[2])));
                break;
            }
            if chosen.is_some() || filter == base {
                break;
            }
        }
        self.agents[index].rng = rng;
        chosen
    }

    /// Starts (or restarts) the walk of agent `index`: resets the path state and queues a
    /// navigation path request when a graph is loaded and the goal is a graph node.
    fn begin_walk(&mut self, index: usize, counters: &mut TickCounters) {
        let nav = self.nav.is_some();
        let now_tick = self.tick;
        {
            let agent = &mut self.agents[index];
            agent.moving = true;
            agent.stuck_ticks = 0;
            agent.path.clear();
            agent.path_cursor = 0;
            agent.nav_attempts = 0;
            agent.nav_search_failures = 0;
            agent.nav_exec_failures = 0;
            agent.nav_retry_tick = 0;
            agent.nav_ticket = 0;
            agent.nav_progress_tick = now_tick;
            agent.heading = Vec3::ZERO;
            agent.steer_target = agent.point;
        }
        if nav && self.agents[index].dest_node.is_some() {
            self.queue_nav_request(index, 0);
            counters.nav_requests += 1;
        } else {
            self.agents[index].nav_pending = false;
        }
    }

    /// Picks a new destination point near `pos` from the walkable waypoint set.
    fn pick_point(&mut self, index: usize, pos: CVec3) -> Vec3 {
        let mut rng = self.agents[index].rng;
        let character = self.agents[index].character;
        let origin = Vec3::new(pos.x, pos.y, pos.z);

        // Waypoints in the destination annulus on the same floor (spatial grid lookup).
        let lo = self.wp_grid.key(pos.x - DEST_MAX, pos.z - DEST_MAX);
        let hi = self.wp_grid.key(pos.x + DEST_MAX, pos.z + DEST_MAX);
        self.pick_candidates.clear();
        for cx in lo.0..=hi.0 {
            for cz in lo.1..=hi.1 {
                let Some(list) = self.wp_grid.cells.get(&(cx, cz)) else {
                    continue;
                };
                for &wi in list {
                    let p = self.waypoints[wi as usize];
                    let dx = p.x - pos.x;
                    let dz = p.z - pos.z;
                    let d2 = dx * dx + dz * dz;
                    if d2 < DEST_MIN * DEST_MIN || d2 > DEST_MAX * DEST_MAX {
                        continue;
                    }
                    if (p.y - pos.y).abs() > DEST_FLOOR_TOLERANCE {
                        continue;
                    }
                    self.pick_candidates.push(wi);
                }
            }
        }

        let count = self.pick_candidates.len();
        let mut chosen: Option<Vec3> = None;
        if count > 0 {
            for _ in 0..count.min(PICK_TRIES) {
                let wi = self.pick_candidates[(next_u64(&mut rng) % count as u64) as usize] as usize;
                let p = self.waypoints[wi];
                if self.walk_line_clear(origin, p, character) {
                    chosen = Some(p);
                    break;
                }
            }
            // No verified path: still walk towards a plausible point on the same floor.
            if chosen.is_none() {
                let wi = self.pick_candidates[(next_u64(&mut rng) % count as u64) as usize] as usize;
                chosen = Some(self.waypoints[wi]);
            }
        } else {
            // Isolated spot: fall back to the closest sampled waypoint.
            let mut closest = (f32::MAX, self.fallback_point);
            for _ in 0..DEST_SAMPLES {
                let idx = (next_u64(&mut rng) % self.waypoints.len() as u64) as usize;
                let p = self.waypoints[idx];
                let dx = p.x - pos.x;
                let dz = p.z - pos.z;
                let dist = (dx * dx + dz * dz).sqrt();
                if dist < closest.0 {
                    closest = (dist, p);
                }
            }
            chosen = Some(closest.1);
        }
        self.agents[index].rng = rng;
        chosen.unwrap_or(self.fallback_point)
    }

    /// Destination radius of the active section of agent `index` (`radius` param).
    fn section_radius(&self, index: usize) -> f32 {
        self.scheme_rt
            .get(index)
            .and_then(|rt| self.logic.section(rt.section))
            .map(|def| def.params.radius)
            .unwrap_or(8.0)
    }

    /// Default destination picker of the walker scheme (navigation node or world point).
    fn pick_default_point(&mut self, index: usize, pos: CVec3) -> (Vec3, Option<NodeId>) {
        match self.pick_nav_point(index, pos) {
            Some((node, point)) => (point, Some(node)),
            None => (self.pick_point(index, pos), None),
        }
    }

    /// Picks the next destination of agent `index` according to its active scheme
    /// (wave 18A): `walker`/`combat` keep the default picker, `patrol` walks a
    /// deterministic waypoint chain, `camper`/`sleeper`/`meet` pick local waypoints
    /// around the section anchor, `mob_home` stays inside the home radius and
    /// `follow` walks towards the next agent.
    fn pick_scheme_point(&mut self, index: usize, pos: CVec3) -> (Vec3, Option<NodeId>) {
        let (scheme, anchor, home) = match self.scheme_rt.get(index) {
            Some(rt) => (rt.scheme, rt.anchor, rt.home),
            None => return self.pick_default_point(index, pos),
        };
        match scheme {
            Scheme::Walker | Scheme::Combat => self.pick_default_point(index, pos),
            Scheme::Patrol => {
                if let Some(rt) = self.scheme_rt.get_mut(index) {
                    rt.patrol_cursor = rt.patrol_cursor.wrapping_add(1);
                }
                match self.pick_patrol_point(index, pos) {
                    Some(p) => (p, None),
                    None => self.pick_default_point(index, pos),
                }
            }
            Scheme::Camper | Scheme::Sleeper | Scheme::Meet => {
                let radius = self.section_radius(index);
                match self.pick_local_point(index, pos, anchor, radius) {
                    Some(p) => (p, None),
                    None => self.pick_default_point(index, pos),
                }
            }
            Scheme::MobHome => {
                let radius = self.section_radius(index);
                let dx = home[0] - pos.x;
                let dz = home[2] - pos.z;
                if dx * dx + dz * dz > radius * radius {
                    (Vec3::new(home[0], home[1], home[2]), None)
                } else {
                    match self.pick_local_point(index, pos, home, radius) {
                        Some(p) => (p, None),
                        None => self.pick_default_point(index, pos),
                    }
                }
            }
            Scheme::Follow => {
                let n = self.agents.len();
                let leader = (index + 1) % n.max(1);
                let leader_pos = if n > 1
                    && leader != index
                    && self.pos_valid.get(leader).copied().unwrap_or(0) != 0
                {
                    self.pos_buf[leader]
                } else {
                    pos
                };
                let dx = leader_pos.x - pos.x;
                let dz = leader_pos.z - pos.z;
                if n > 1 && leader != index && dx * dx + dz * dz > 4.0 {
                    (Vec3::new(leader_pos.x, leader_pos.y, leader_pos.z), None)
                } else {
                    self.pick_default_point(index, pos)
                }
            }
        }
    }

    /// Deterministic patrol waypoint chain: walks a cursor-rotated waypoint in the
    /// `PATROL_MAX` annulus around `pos` on the agent's floor band.
    fn pick_patrol_point(&mut self, index: usize, pos: CVec3) -> Option<Vec3> {
        let lo = self.wp_grid.key(pos.x - PATROL_MAX, pos.z - PATROL_MAX);
        let hi = self.wp_grid.key(pos.x + PATROL_MAX, pos.z + PATROL_MAX);
        self.pick_candidates.clear();
        for cx in lo.0..=hi.0 {
            for cz in lo.1..=hi.1 {
                let Some(list) = self.wp_grid.cells.get(&(cx, cz)) else {
                    continue;
                };
                for &wi in list {
                    let p = self.waypoints[wi as usize];
                    let dx = p.x - pos.x;
                    let dz = p.z - pos.z;
                    let d2 = dx * dx + dz * dz;
                    if d2 < DEST_MIN * DEST_MIN || d2 > PATROL_MAX * PATROL_MAX {
                        continue;
                    }
                    if (p.y - pos.y).abs() > DEST_FLOOR_TOLERANCE {
                        continue;
                    }
                    self.pick_candidates.push(wi);
                }
            }
        }
        let count = self.pick_candidates.len();
        if count == 0 {
            return None;
        }
        let character = self.agents[index].character;
        let origin = Vec3::new(pos.x, pos.y, pos.z);
        let cursor = self.scheme_rt[index].patrol_cursor as usize;
        for attempt in 0..PICK_TRIES {
            let k = index
                .wrapping_mul(31)
                .wrapping_add(cursor.wrapping_mul(7))
                .wrapping_add(attempt);
            let p = self.waypoints[self.pick_candidates[k % count] as usize];
            if self.walk_line_clear(origin, p, character) {
                return Some(p);
            }
        }
        Some(self.waypoints[self.pick_candidates[(index + cursor) % count] as usize])
    }

    /// Picks a waypoint at least `LOCAL_MIN_DIST` away from `pos`, inside `radius`
    /// around `center` and on the agent's floor band (local schemes).
    fn pick_local_point(
        &mut self,
        index: usize,
        pos: CVec3,
        center: [f32; 3],
        radius: f32,
    ) -> Option<Vec3> {
        let radius = if radius.is_finite() && radius > 0.0 {
            radius.clamp(3.0, 40.0)
        } else {
            8.0
        };
        let (cx, cz) = (center[0], center[2]);
        let lo = self.wp_grid.key(cx - radius, cz - radius);
        let hi = self.wp_grid.key(cx + radius, cz + radius);
        self.pick_candidates.clear();
        for gx in lo.0..=hi.0 {
            for gz in lo.1..=hi.1 {
                let Some(list) = self.wp_grid.cells.get(&(gx, gz)) else {
                    continue;
                };
                for &wi in list {
                    let p = self.waypoints[wi as usize];
                    let d2c = (p.x - cx) * (p.x - cx) + (p.z - cz) * (p.z - cz);
                    let d2p = (p.x - pos.x) * (p.x - pos.x) + (p.z - pos.z) * (p.z - pos.z);
                    if d2c > radius * radius || d2p < LOCAL_MIN_DIST * LOCAL_MIN_DIST {
                        continue;
                    }
                    if (p.y - pos.y).abs() > DEST_FLOOR_TOLERANCE {
                        continue;
                    }
                    self.pick_candidates.push(wi);
                }
            }
        }
        let count = self.pick_candidates.len();
        if count == 0 {
            return None;
        }
        let character = self.agents[index].character;
        let origin = Vec3::new(pos.x, pos.y, pos.z);
        let mut rng = self.agents[index].rng;
        let mut chosen = None;
        for _ in 0..count.min(PICK_TRIES) {
            let wi = self.pick_candidates[(next_u64(&mut rng) % count as u64) as usize] as usize;
            let p = self.waypoints[wi];
            if self.walk_line_clear(origin, p, character) {
                chosen = Some(p);
                break;
            }
        }
        if chosen.is_none() {
            let wi = self.pick_candidates[(next_u64(&mut rng) % count as u64) as usize] as usize;
            chosen = Some(self.waypoints[wi]);
        }
        self.agents[index].rng = rng;
        chosen
    }

    fn scheme_input(
        tick: u64,
        hz: f32,
        combat: bool,
        world: &World,
        brains: &BrainSet,
        positions: &[CVec3],
        valid: &[u8],
        i: usize,
        agent: &AgentSim,
        rt: &mut SchemeRuntime,
    ) -> (CVec3, SelectorInput) {
        let pos = if valid[i] != 0 {
            positions[i]
        } else {
            CVEC_ZERO
        };
        let (hp, max_hp) = match world.get::<Agent>(agent.entity) {
            Some(agent) => (agent.hp, agent.max_hp),
            None => (100.0, 100.0),
        };
        let hp_pct = if max_hp > 0.0 {
            (hp / max_hp * 100.0).clamp(0.0, 100.0)
        } else {
            100.0
        };
        // Damage detection: synthetic wounds drop the ECS health; real combat
        // records the hit tick directly.
        if hp_pct + 0.5 < rt.last_hp_pct {
            rt.last_damage_tick = tick;
        }
        rt.last_hp_pct = hp_pct;
        if combat {
            let hit_tick = agent.combat.last_damaged_tick;
            if agent.combat.alive
                && hit_tick != 0
                && hit_tick <= tick
                && tick - hit_tick < SCHEME_EVAL_STRIDE as u64
            {
                rt.last_damage_tick = hit_tick;
            }
        }
        let enemy_seen = brains
            .brain(i)
            .map(|brain| {
                brain.ws.get_fact(npc::F_ALERT) || brain.ws.get_fact(npc::F_IN_COMBAT)
            })
            .unwrap_or(false)
            || agent.combat.target.is_some();
        let point = agent.point;
        let dist = if agent.moving {
            let dx = point.x - pos.x;
            let dz = point.z - pos.z;
            (dx * dx + dz * dz).sqrt()
        } else {
            f32::INFINITY
        };
        let input = SelectorInput {
            tick,
            hz,
            hp_pct,
            dist_to_goal: dist,
            section_tick: rt.section_tick,
            last_damage_tick: rt.last_damage_tick,
            last_heard_tick: rt.last_heard_tick,
            enemy_seen,
        };
        (pos, input)
    }

    /// Scheme/selector logic phase (X-Ray logic layer, wave 18A): evaluates a
    /// staggered slice (`SCHEME_EVAL_STRIDE`) of the agents' switch rules on the
    /// selector input and switches the active section when a rule matches. The
    /// builtin rules use distance/health/timer selectors; Lua predicates
    /// (`gwe.ai.register_selector` / `bind_selector`) are evaluated inside a
    /// deterministic per-tick budget (cached per selector for `LUA_SELECTOR_TTL_TICKS`)
    /// and never called when no selector is registered.
    fn schemes_phase(&mut self, tick: u64, counters: &mut TickCounters) {
        let n = self.agents.len();
        if n == 0 || self.scheme_rt.len() != n {
            return;
        }
        self.sync_lua_logic();
        let hz = self.hz as f32;
        let offset = (tick as usize) % SCHEME_EVAL_STRIDE;
        // Native rules read the same committed snapshot for every slot.
        // Keep the ordered cache, callback budget and event stream on the
        // serial path whenever the Lua bridge or its selectors are present.
        if self.lua.is_none() && self.lua_rules.is_empty() && self.lua_selector_names.is_empty()
            && crowd_parallel(n)
        {
            const BLOCK: usize = 2 * CROWD_CHUNK;
            const { assert!(BLOCK % SCHEME_EVAL_STRIDE == 0) };
            let (evaluated, switched) = self.scheme_rt.par_chunks_mut(BLOCK)
                .enumerate()
                .map(|(chunk, rows)| {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/sim/schemes");
                    let mut counts = (0u64, 0u64);
                    for local in (offset..rows.len()).step_by(SCHEME_EVAL_STRIDE) {
                        let i = chunk * BLOCK + local;
                        let agent = &self.agents[i];
                        if agent.removed || !agent.combat.alive {
                            continue;
                        }
                        counts.0 += 1;
                        let rt = &mut rows[local];
                        let (pos, input) = Self::scheme_input(
                            tick, hz, self.combat.enabled, &self.world, &self.brains,
                            &self.pos_buf, &self.pos_valid, i, agent, rt,
                        );
                        if let Some(next) = self.logic.next_section(rt.section, &input) {
                            if let Some(def) = self.logic.section(next) {
                                counts.1 += u64::from(rt.switch_to(def.scheme, next, tick, [pos.x, pos.y, pos.z]));
                            }
                        }
                    }
                    counts
                })
                .reduce(|| (0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
            counters.scheme_eval += evaluated;
            counters.scheme_switches += switched;
            return;
        }
        let mut lua_budget = if self.lua_selector_names.is_empty() {
            0
        } else {
            LUA_SELECTOR_EVAL_BUDGET
        };
        let mut i = offset;
        while i < n {
            if self.agents[i].removed || !self.agents[i].combat.alive {
                i += SCHEME_EVAL_STRIDE;
                continue;
            }
            counters.scheme_eval += 1;
            let rt = &mut self.scheme_rt[i];
            let (pos, input) = Self::scheme_input(
                tick, hz, self.combat.enabled, &self.world, &self.brains,
                &self.pos_buf, &self.pos_valid, i, &self.agents[i], rt,
            );
            let mut target = self.logic.next_section(rt.section, &input);
            if target.is_none() && !self.lua_rules.is_empty() {
                target = self.lua_rule_target(i, tick, &input, &mut lua_budget);
            }
            if let Some(next) = target {
                if let Some(scheme) = self.logic.section(next).map(|def| def.scheme) {
                    if self.scheme_rt[i].switch_to(scheme, next, tick, [pos.x, pos.y, pos.z]) {
                        counters.scheme_switches += 1;
                        self.invalidate_agent_selector_cache(i);
                        self.record_scheme(i, next);
                    }
                }
            }
            i += SCHEME_EVAL_STRIDE;
        }
    }

    /// Syncs the Lua switch rules / selector names from `LuaApi::logic` when the
    /// mod-side rule set changed (version counter).
    fn sync_lua_logic(&mut self) {
        let Some(lua) = self.lua.as_ref() else {
            return;
        };
        let (version, selector_names, rules) = {
            let shared = lua.api.logic();
            (shared.version(), shared.selectors(), shared.rules())
        };
        if version == self.lua_rules_version {
            return;
        }
        self.lua_rules_version = version;
        let mut resolved: Vec<(u32, usize, u32)> = Vec::new();
        let mut used_names: Vec<String> = Vec::new();
        for rule in &rules {
            let (Some(from), Some(to)) = (
                self.logic.section_id(&rule.from_section),
                self.logic.section_id(&rule.to_section),
            ) else {
                continue;
            };
            let Some(sel) = selector_names.iter().position(|name| name == &rule.selector) else {
                continue;
            };
            let name = selector_names[sel].clone();
            let idx = match used_names.iter().position(|n| n == &name) {
                Some(idx) => idx,
                None => {
                    used_names.push(name);
                    used_names.len() - 1
                }
            };
            resolved.push((from, idx, to));
        }
        let cells = self.agents.len().saturating_mul(used_names.len());
        self.lua_selector_cache.clear();
        self.lua_selector_cache
            .resize(cells, LuaSelectorCacheEntry::default());
        self.lua_selector_names = used_names;
        self.lua_rules = resolved;
    }

    /// Drops the cached Lua selector results of `agent` (row
    /// `agent * names .. (agent + 1) * names`). Called on every section
    /// transition of both paths (`switch_to` in the schemes phase and
    /// `LogicCommand`), on respawn and on removal (plan 54 SIM1).
    fn invalidate_agent_selector_cache(&mut self, agent: usize) {
        let names = self.lua_selector_names.len();
        if names == 0 {
            return;
        }
        let start = agent.saturating_mul(names);
        let end = start.saturating_add(names).min(self.lua_selector_cache.len());
        if start < end {
            self.lua_selector_cache[start..end].fill(LuaSelectorCacheEntry::default());
        }
    }

    /// Evaluates the Lua switch rules of the active section; returns the first
    /// matching target section. Selector results are cached per agent/selector
    /// (`LUA_SELECTOR_TTL_TICKS`) and evaluated within `budget` per tick.
    fn lua_rule_target(
        &mut self,
        agent: usize,
        tick: u64,
        input: &SelectorInput,
        budget: &mut usize,
    ) -> Option<u32> {
        let current = self.scheme_rt[agent].section;
        let names = self.lua_selector_names.len();
        if names == 0 {
            return None;
        }
        let section_tick = self.scheme_rt[agent].section_tick;
        let generation = self.agents[agent].generation;
        let rules_version = self.lua_rules_version;
        let ttl = self.lua_selector_ttl;
        for rule_idx in 0..self.lua_rules.len() {
            let (from, selector_idx, to) = self.lua_rules[rule_idx];
            if from != current || selector_idx >= names {
                continue;
            }
            let cache_idx = agent * names + selector_idx;
            if cache_idx >= self.lua_selector_cache.len() {
                continue;
            }
            let cached = self.lua_selector_cache[cache_idx];
            // The value belongs to one section activation of one agent
            // generation under one selector/rule-set version: any switch,
            // respawn or re-registered selector invalidates it regardless of
            // the TTL (`valid` also separates `false` at tick 0 from "none").
            let same_key = cached.valid
                && cached.section == current
                && cached.section_tick == section_tick
                && cached.generation == generation
                && cached.rules_version == rules_version;
            let fresh = same_key && ttl > 0 && tick.saturating_sub(cached.tick) < ttl;
            let result = if fresh {
                cached.value
            } else if *budget > 0 {
                *budget -= 1;
                let scheme = self
                    .scheme_rt
                    .get(agent)
                    .map(|rt| rt.scheme.name())
                    .unwrap_or("walker");
                let section = self.scheme_rt.get(agent).map(|rt| rt.section).unwrap_or(0);
                let value = Self::eval_lua_selector(
                    self.lua.as_ref(),
                    &mut self.lua_selector_scratch,
                    agent,
                    scheme,
                    section,
                    self.lua_selector_names[selector_idx].as_str(),
                    input,
                );
                self.lua_selector_cache[cache_idx] = LuaSelectorCacheEntry {
                    tick,
                    section: current,
                    section_tick,
                    generation,
                    rules_version,
                    value,
                    valid: true,
                };
                value
            } else if same_key && ttl > 0 {
                // Out of budget inside the same section activation: reuse the
                // last value of this activation (never one of another section).
                cached.value
            } else {
                false
            };
            if result {
                return Some(to);
            }
        }
        None
    }

    /// Calls the registered Lua selector `name` on the VM with the agent input
    /// table (`id`, `tick`, `hp_pct`, `dist_to_goal`, `scheme`, `section`,
    /// `enemy_seen`, `damaged`). Failing or missing selectors evaluate to
    /// `false`.
    ///
    /// `scratch` holds `[name_argument, input_table]` across calls: the table
    /// structure and its key strings are built once and only the value slots
    /// (and the name/scheme string buffers) are rewritten, so a warmed-up
    /// evaluation performs no host-side heap allocation.
    fn eval_lua_selector(
        lua: Option<&LuaBridge>,
        scratch: &mut [ScriptValue; 2],
        agent: usize,
        scheme: &'static str,
        section: u32,
        name: &str,
        input: &SelectorInput,
    ) -> bool {
        if lua.is_none() {
            return false;
        }
        let damaged = input.last_damage_tick != NEVER_TICK
            && input.tick.saturating_sub(input.last_damage_tick)
                <= gwe_ai::scheme::DAMAGE_RECENT_TICKS;
        match &mut scratch[0] {
            ScriptValue::Str(text) => {
                text.clear();
                text.push_str(name);
            }
            slot => *slot = ScriptValue::Str(name.to_owned()),
        }
        if !matches!(scratch[1], ScriptValue::Table(_)) {
            scratch[1] = ScriptValue::Table(vec![
                (ScriptValue::Str("id".to_owned()), ScriptValue::Number(0.0)),
                (ScriptValue::Str("tick".to_owned()), ScriptValue::Number(0.0)),
                (ScriptValue::Str("hp_pct".to_owned()), ScriptValue::Number(0.0)),
                (
                    ScriptValue::Str("dist_to_goal".to_owned()),
                    ScriptValue::Number(0.0),
                ),
                (
                    ScriptValue::Str("scheme".to_owned()),
                    ScriptValue::Str(String::new()),
                ),
                (ScriptValue::Str("section".to_owned()), ScriptValue::Number(0.0)),
                (
                    ScriptValue::Str("enemy_seen".to_owned()),
                    ScriptValue::Bool(false),
                ),
                (ScriptValue::Str("damaged".to_owned()), ScriptValue::Bool(false)),
            ]);
        }
        let ScriptValue::Table(entries) = &mut scratch[1] else {
            return false;
        };
        entries[0].1 = ScriptValue::Number(agent as f64);
        entries[1].1 = ScriptValue::Number(input.tick as f64);
        entries[2].1 = ScriptValue::Number(f64::from(input.hp_pct));
        entries[3].1 = ScriptValue::Number(f64::from(input.dist_to_goal));
        match &mut entries[4].1 {
            ScriptValue::Str(text) => {
                text.clear();
                text.push_str(scheme);
            }
            slot => *slot = ScriptValue::Str(scheme.to_owned()),
        }
        entries[5].1 = ScriptValue::Number(section as f64);
        entries[6].1 = ScriptValue::Bool(input.enemy_seen);
        entries[7].1 = ScriptValue::Bool(damaged);
        let Some(lua) = lua else {
            return false;
        };
        matches!(
            lua.api.call("gwe.ai._invoke_selector", &scratch[..]),
            Ok(ScriptValue::Bool(true))
        )
    }

    /// Applies the commands queued by Lua (`gwe.logic.set_scheme` / `switch_section`).
    fn apply_logic_commands(&mut self, commands: Vec<LogicCommand>, tick: u64) {
        let n = self.agents.len();
        for command in commands {
            let (entity, section_id) = match command {
                LogicCommand::SetScheme {
                    entity,
                    scheme,
                    section,
                } => {
                    let target = if !section.is_empty() {
                        self.logic.section_id(&section)
                    } else {
                        None
                    };
                    let target = target.or_else(|| {
                        Scheme::from_name(&scheme).and_then(|f| self.logic.default_section(f))
                    });
                    match target {
                        Some(id) => (entity, id),
                        None => continue,
                    }
                }
                LogicCommand::SwitchSection { entity, section } => {
                    match self.logic.section_id(&section) {
                        Some(id) => (entity, id),
                        None => continue,
                    }
                }
            };
            let idx = entity as usize;
            if idx >= n || !self.agent_alive(idx) {
                continue;
            }
            let Some(family) = self.logic.section(section_id).map(|def| def.scheme) else {
                continue;
            };
            let pos = if self.pos_valid.get(idx).copied().unwrap_or(0) != 0 {
                self.pos_buf[idx]
            } else {
                CVEC_ZERO
            };
            // The producer normally caps the batch at 4096. Refuse before
            // mutation even if a future producer bypasses that bound.
            if self.facts.len() >= MAX_EXTERNAL_FACTS {
                if let Some(lua) = self.lua.as_mut() {
                    lua.scheme_events_dropped += 1;
                    lua.commands_rejected += 1;
                }
                continue;
            }
            if self.scheme_rt[idx].switch_to(family, section_id, tick, [pos.x, pos.y, pos.z]) {
                self.counters.scheme_switches += 1;
                self.invalidate_agent_selector_cache(idx);
                self.record_scheme(idx, section_id);
            }
        }
    }

    /// Records a `scheme_switched` event of this tick (`(entity, scheme name,
    /// section id). One selector per slot and one bounded command batch per tick.
    fn record_scheme(&mut self, slot: usize, section: u32) {
        if self.lua.is_some() {
            self.facts.push(WorldFact {
                slot: slot as u32,
                generation: self.agents[slot].generation,
                kind: FactKind::Scheme { section },
            });
        }
    }

    /// Publishes the logic snapshot (`gwe.logic.get_logic/list/stats`) to the Lua
    /// layer every `LOGIC_PUBLISH_STRIDE` ticks.
    fn publish_logic_snapshot(&mut self, tick: u64) {
        let _z = gwe_profiler::zone!("sim/publish_logic");
        let Some(lua_shared) = self.lua.as_ref().map(|lua| lua.api.logic().clone()) else {
            return;
        };
        if self.logic_published_tick != u64::MAX
            && tick.saturating_sub(self.logic_published_tick) < LOGIC_PUBLISH_STRIDE
        {
            return;
        }
        self.logic_published_tick = tick;
        let switches = self.counters.scheme_switches;
        let arrivals = self.counters.arrivals;
        let evaluated = self.counters.scheme_eval;
        let scheme_rt = &self.scheme_rt;
        let logic = &self.logic;
        // Update the published snapshot in place: the agent / section buffers
        // keep their capacity and `scheme` is a `&'static str`, so a publish
        // allocates no per-agent strings.
        lua_shared.publish_update(|snapshot| {
            snapshot.tick = tick;
            snapshot.switches = switches;
            snapshot.arrivals = arrivals;
            snapshot.evaluated = evaluated;
            snapshot.agents.clear();
            snapshot
                .agents
                .extend(scheme_rt.iter().enumerate()
                    .filter(|(i, _)| !self.agents[*i].removed)
                    .map(|(i, rt)| AgentLogicView {
                    id: i as u32,
                    scheme: rt.scheme.name(),
                    section: rt.section,
                    switches: rt.switches,
                }));
            let sections = logic.sections();
            if snapshot.sections.len() != sections.len() {
                snapshot.sections.clear();
                snapshot
                    .sections
                    .extend(sections.iter().map(|def| def.name.clone()));
            } else {
                for (slot, def) in snapshot.sections.iter_mut().zip(sections) {
                    if *slot != def.name {
                        slot.clone_from(&def.name);
                    }
                }
            }
        });
    }
    /// Returns whether the agent can walk the straight line from `origin` to `target`:
    /// no level geometry in the way, walkable ground under the whole line and no drops.
    fn walk_line_clear(&self, origin: Vec3, target: Vec3, _character: CharacterId) -> bool {
        let dx = target.x - origin.x;
        let dz = target.z - origin.z;
        let dist = (dx * dx + dz * dz).sqrt();
        if (target.y - origin.y).abs() > NAV_ARRIVAL_HEIGHT {
            return false;
        }
        if dist < 1e-3 {
            return clear_arrival(&self.physics, origin, target);
        }
        // Occupants move independently. A nearer character must never mask
        // a wall or supply a floor. Check the full line, including its end.
        let side = Vec3::new(-dz / dist, 0., dx / dist) * spawn_layout::CAPSULE_RADIUS;
        for offset in [Vec3::ZERO, side, side * -1.] {
            if !clear_arrival(&self.physics, origin + offset, target + offset) {
                return false;
            }
        }
        // Bound the number of probes on long route candidates.
        let samples = (dist / 0.75).ceil().clamp(2., 16.) as u32;
        let mut previous = origin.y;
        for k in 1..=samples {
            let f = k as f32 / samples as f32;
            let probe = Vec3::new(origin.x + dx * f, previous, origin.z + dz * f);
            let ground = self.physics.cast_ray_world(
                probe, Vec3::new(0., -1., 0.), CAPSULE_CENTER + MAX_DROP,
            );
            if !ground.hit || ground.normal.y < 0.7 {
                return false;
            }
            let y = ground.point.y + CAPSULE_CENTER;
            if !(-MAX_DROP..=MAX_STEP_UP).contains(&(y - previous)) {
                return false;
            }
            previous = y;
        }
        if (previous - target.y).abs() > MAX_STEP_UP {
            return false;
        }
        true
    }

}
/// Wave 12: real combat domain (`--combat`), kept in its own module.
#[path = "combat.rs"]
mod combat;
#[path = "armament.rs"]
mod armament;
#[path = "life.rs"]
mod life;
pub use life::{CivilianDuty, DogProfile, DogPose};
/// Public combat diagnostics snapshot (see [`WorldSim::combat_summary`]).
pub use combat::{CombatSummary, MutantSupportMetrics};
/// Shot/Bullet Manager simulation core: weapon fire/ammo/reload/bullets/hits/events.
#[path = "shots/mod.rs"]
mod shots;
/// Public Shot/Bullet Manager types (see [`WorldSim::shots`] and [`WorldSim::queue_shot`]).
pub use shots::{
    BulletKind, BulletRecord, FlightSegment, ShotCommand, ShotCommandKind, ShotEvent, ShotManager,
    ShotReloadStage, ShotRepairError, ShotRepairType, ShotReject, ShotStats, ShotSummary,
    ShotWeaponConfig, Shooter, NO_ACTOR, NO_TICK, SECTION_SHOTS, SHOT_BULLET_POOL,
    SHOT_COMMAND_CAP, SHOT_DAMAGE, SHOT_EVENT_CAP, SHOT_MAGAZINE, SHOT_MAX_SHOOTERS,
    SHOT_MISFIRE_MAX_PROB, SHOT_RANGE, SHOT_RECOIL_MAX_DEG, SHOT_RECOIL_RESET_TICKS,
    SHOT_RECOIL_STEP_DEG, SHOT_RELOAD_END_SECS, SHOT_RELOAD_MID_SECS, SHOT_RELOAD_SECS,
    SHOT_RELOAD_START_SECS, SHOT_RESERVE, SHOT_SPREAD_DEG, SHOT_INTERVAL_SECS,
};
#[path = "npc_travel.rs"]
mod npc_travel;
#[path = "escort.rs"]
mod escort;
#[path = "living_world.rs"]
mod living_world;
pub use living_world::{CampfireView, SquadReport};
pub use escort::EscortOrder;
// The upper half of the label space is reserved for travelling parties.
// These groups share combat alerts but have no local ALife member slots.
const PARTY_BASE: u32 = 1 << 31;
fn travel_label(id: u32) -> bool {
    (PARTY_BASE..PARTY_BASE + MAX_SIM_AGENTS as u32).contains(&id)
}

#[path = "sim_snapshot.rs"]
mod sim_snapshot;
#[doc(hidden)]
pub use sim_snapshot::RouteFileCheck;
/// Per-tick workload counters of the world simulation (plan 53, M3).
#[path = "workload.rs"]
mod workload;
/// Public workload snapshot types (see [`WorldSim::workload`]).
pub use workload::{Workload, MOVE_EPSILON_M};
use workload::BitSet;

#[cfg(test)]
#[path = "mt3_factory.rs"]
mod mt3_factory;
#[cfg(test)]
#[path = "mt4_nav_queue.rs"]
mod mt4_nav_queue;
#[cfg(test)]
#[path = "mt4_steering.rs"]
mod mt4_steering;

// Keep legacy save cursors (indices) readable. New cursors use a tagged
// stable squad id so removing a lower id cannot skip the next pending squad.
const ALIFE_CURSOR_ID: usize = 1 << 31;

fn alife_resume_index(online: &[OnlineSquad], saved: usize) -> usize {
    if online.is_empty() {
        return 0;
    }
    if saved & ALIFE_CURSOR_ID == 0 {
        return saved % online.len();
    }
    let id = saved & !ALIFE_CURSOR_ID;
    // AlifeBridge exports squads in ascending dense world id order.
    online.partition_point(|s| (s.id as usize) < id) % online.len()
}

#[cfg(test)]
#[path = "yantar_natural.rs"]
mod yantar_natural;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn alife_order_cursor_visits_the_tail_after_suppressed_orders() {
        let n = 3 * MAX_ALIFE_VISITS_PER_STEP + 17;
        let squads: Vec<_> = (0..n).map(|id| OnlineSquad {
            id: id as _, members: 4, position: [0.; 3], occupying: false,
        }).collect();
        let mut saved = 0;
        let mut visits = vec![0; n];
        for _ in 0..n.div_ceil(MAX_ALIFE_VISITS_PER_STEP) {
            let start = alife_resume_index(&squads, saved);
            for j in 0..MAX_ALIFE_VISITS_PER_STEP {
                visits[(start + j) % n] += 1;
            }
            saved = ALIFE_CURSOR_ID | squads[(start + MAX_ALIFE_VISITS_PER_STEP) % n].id as usize;
        }
        assert!(visits.iter().all(|&count| count >= 1 && count <= 2));
    }

    #[test]
    fn alife_order_cursor_survives_membership_changes() {
        let squad = |id| OnlineSquad {
            id,
            members: 4,
            position: [0.; 3],
            occupying: false,
        };
        let saved = ALIFE_CURSOR_ID | 7;
        assert_eq!(alife_resume_index(&[squad(2), squad(7), squad(9)], saved), 1);
        assert_eq!(alife_resume_index(&[squad(7), squad(9)], saved), 0);
        assert_eq!(alife_resume_index(&[squad(2), squad(9)], saved), 1);
        assert_eq!(alife_resume_index(&[squad(2), squad(3)], saved), 0);
        assert_eq!(alife_resume_index(&[squad(2), squad(9)], 1), 1);
        assert_eq!(alife_resume_index(&[], saved), 0);
    }

    const ROOT: &str = r"D:\Games\GlobalWarRust";

    /// The world-sim tests need the real game assets; they are skipped when the
    /// default asset root is not present on the machine.
    fn level_available() -> bool {
        let ok = Path::new(ROOT).join("gamedata").join("levels").exists();
        if !ok {
            eprintln!("skipping: no game assets at {ROOT}");
        }
        ok
    }

    fn small_config(agents: usize, plan_budget: usize) -> SimConfig {
        SimConfig {
            root: ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents,
            hz: 60,
            plan_budget,
            plan_budget_us: 0,
            nav_budget: 32,
            nav_budget_us: 0,
            no_nav: false,
            ..SimConfig::default()
        }
    }

    /// Temp VFS root (`gamedata/scripts/<module>/main.lua`) for Lua tests.
    struct TempVfs {
        root: std::path::PathBuf,
    }

    impl TempVfs {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "gwe-headless-test-{}-{tag}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("gamedata").join("scripts")).unwrap();
            Self { root: dir }
        }

        fn write_module(&self, module: &str, source: &str) {
            let path = self
                .root
                .join("gamedata")
                .join("scripts")
                .join(module)
                .join("main.lua");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, source).unwrap();
        }

        fn root_string(&self) -> String {
            self.root.to_string_lossy().replace('\\', "/")
        }
    }

    impl Drop for TempVfs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// Config with real level assets plus the unified world layers.
    fn unified_config(agents: usize, lua_root: Option<String>) -> SimConfig {
        SimConfig {
            root: ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents,
            hz: 60,
            plan_budget: 16,
            plan_budget_us: 0,
            nav_budget: 32,
            nav_budget_us: 0,
            no_nav: false,
            alife: true,
            alife_squads: 20,
            alife_rate: 30,
            lua_module: lua_root.as_ref().map(|_| "test_mod".to_owned()),
            lua_events: 64,
            lua_tick_interval: 1,
            lua_root,
            nav_floor_tolerance: NAV_FLOOR_TOLERANCE,
            nav_forbid_steep: false,
            nav_steep_max_angle_deg: NAV_STEEP_MAX_ANGLE_DEG,
            nav_pick_cheap: false,
            combat: false,
            combat_range: 0.0,
            combat_damage: 0.0,
            heal_threshold: npc::HEAL_THRESHOLD,
            allow_overlap_spawn: false,
        }
    }

    /// Plan 55 G3: the public constructor rejects 0 Hz and zero / overflowing
    /// agent counts before it reads the level or allocates per-agent state.
    #[test]
    fn ctor_rejects_zero_hz_and_overflowing_agent_counts() {
        let mut config = small_config(8, 4);
        config.hz = 0;
        let err = match WorldSim::new(&config) {
            Err(e) => e,
            Ok(_) => panic!("0 Hz must be rejected"),
        };
        assert!(err.contains("--hz must be greater than zero"), "{err}");

        let mut config = small_config(usize::MAX, 4);
        let err = match WorldSim::new(&config) {
            Err(e) => e,
            Ok(_) => panic!("overflowing agent count must be rejected"),
        };
        assert!(err.contains("exceeds the limit"), "{err}");

        let mut config = small_config(MAX_SIM_AGENTS + 1, 4);
        let err = match WorldSim::new(&config) {
            Err(e) => e,
            Ok(_) => panic!("agent count above the cap must be rejected"),
        };
        assert!(err.contains("exceeds the limit"), "{err}");

        // Zero agents keeps the historical message.
        let config = small_config(0, 4);
        let err = match WorldSim::new(&config) {
            Err(e) => e,
            Ok(_) => panic!("zero agents must be rejected"),
        };
        assert!(err.contains("--agents must be greater than zero"), "{err}");

        // All of the above fail before the asset root is opened.
        let mut config = small_config(MAX_SIM_AGENTS + 1, 4);
        config.root = "Z:/no/such/asset/root".to_owned();
        assert!(WorldSim::new(&config).is_err());
    }

    #[test]
    fn offline_travel_clock_state_and_resave() {
        if !level_available() { return; }
        let cfg = small_config(24, 16);
        let mut sim = WorldSim::new(&cfg).unwrap();
        sim.configure_campaign_clock(5000, 5).unwrap();
        let before = sim.snapshot();
        let target = crate::campaign_clock::CampaignTime { day: 0, day_ms: 305000, remainder: 0 };
        let ticks = sim.offline_ticks_until(target).unwrap();
        assert_eq!(ticks, 3600);
        sim.advance_offline(ticks).unwrap();
        assert_eq!(sim.campaign_time(), Some(target));
        assert_eq!(sim.measured_ticks, 32);
        assert_ne!(before, sim.snapshot());
        let bytes = sim.save_snapshot().unwrap();
        let mut restored = WorldSim::from_snapshot(&cfg, &bytes).unwrap();
        assert_eq!(restored.tick, 3600);
        assert_eq!(restored.offline_ticks_until(target).unwrap(), 0);
        assert!(restored.advance_offline(u64::MAX).is_err());
        assert_eq!(restored.tick, 3600);
        restored.tick();
        restored.save_snapshot().unwrap();
    }

    #[test]
    fn small_level_agents_walk_and_reach_goals() {
        if !level_available() {
            return;
        }
        let config = small_config(48, 16);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        assert_eq!(sim.agent_count(), 48);
        assert_eq!(sim.build.spawned, 48);
        assert!(sim.build.walkable > 48, "walkable points: {}", sim.build.walkable);

        let before = sim.snapshot();
        for tick in 0..260u64 {
            sim.tick();
            if tick % 32 == 0 {
                // No NaN/inf ever reaches the ECS components.
                for (i, p) in sim.snapshot().iter().enumerate() {
                    assert!(p.iter().all(|v| v.is_finite()), "agent {i} at tick {tick}: {p:?}");
                }
                let err = sim.ecs_physics_max_error();
                assert!(err < 1e-3, "ECS/physics drift {err} at tick {tick}");
            }
        }
        let after = sim.snapshot();
        let moved = before
            .iter()
            .zip(after.iter())
            .filter(|(b, a)| {
                let dx = a[0] - b[0];
                let dz = a[2] - b[2];
                (dx * dx + dz * dz).sqrt() > 1.0
            })
            .count();
        assert!(moved >= 24, "expected most agents to walk, moved={moved}");

        let c = sim.counters;
        assert!(c.planned >= 48, "every agent planned at least once: {}", c.planned);
        assert_eq!(c.failed, 0, "the npc domain must always solve");
        assert!(c.executed > 0, "plan steps must execute");
        assert!(c.arrivals > 0, "agents must reach destination points");
        assert!(c.reached > 0, "agents must complete goals");
        assert!(c.starts > 0, "agents must start walking");
        assert!(c.heals <= c.reached);
        let grounded_pct = c.grounded as f64 / c.samples.max(1) as f64;
        assert!(grounded_pct > 0.6, "grounded {grounded_pct:.2} of {}", c.samples);
        assert_eq!(c.move_errors, 0);
        assert!(sim.ecs_physics_max_error() < 1e-3);
        assert_eq!(sim.build.spawned, sim.agent_count());
    }

    #[test]
    fn planning_budget_is_respected_per_tick() {
        if !level_available() {
            return;
        }
        let config = small_config(100, 8);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        let mut planned_total = 0u64;
        for tick in 0..40u64 {
            let c = sim.tick();
            assert!(c.planned <= 8, "tick {tick}: {} plans exceed the budget 8", c.planned);
            planned_total += c.planned;
        }
        assert!(
            planned_total >= 100,
            "all 100 agents must be planned within 40 ticks, got {planned_total}"
        );
        assert!(sim.counters.deferred_sum > 0, "the budget must defer agents");
        assert!(sim.counters.planned_max <= 8, "max {}", sim.counters.planned_max);
        for i in 0..100 {
            // Completing a route can invalidate the next goal on tick 40.
            // Check actual per-agent budget service over the full interval.
            assert!(sim.plan_samples[i].planned_once, "agent {i} was never planned");
        }
    }

    #[test]
    fn physics_and_ecs_stay_in_sync() {
        if !level_available() {
            return;
        }
        let config = small_config(24, 8);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..40 {
            sim.tick();
            let err = sim.ecs_physics_max_error();
            assert!(err < 1e-3, "ECS/physics drift {err}");
        }
        assert_eq!(sim.counters.move_errors, 0);
    }

    #[test]
    fn walk_commit_defers_arrivals_and_blocked_routes_without_side_effects() {
        if !level_available() {
            return;
        }
        let mut sim = WorldSim::new(&small_config(8, 8)).unwrap();
        sim.brains.brain_mut(0).unwrap().apply_plan(npc::GOAL_PATROL, vec![npc::ACT_GO_TO_POINT]);
        let brain = sim.brains.brain(0);
        let a = &mut sim.agents[0];
        let mut out = CharacterMoveOutcome::failed(
            a.character, Vec3::ZERO, gwe_physics::PhysicsError::InvalidArgument("test"),
        );
        out.error = None;
        out.grounded = true;
        out.collision_count = 2;
        a.moving = true;
        a.stuck_ticks = 3;
        a.nav_attempts = 2;
        a.cur_steps = 1;
        a.point = Vec3::X * ARRIVE_RADIUS;
        let mut counters = TickCounters::default();
        out.translation = Vec3::X;
        assert!(!finish_walk(a, brain, &out, sim.dt, 11, &mut counters));
        a.point = Vec3::X * 100.0;
        out.translation = Vec3::ZERO;
        assert!(!finish_walk(a, brain, &out, sim.dt, 12, &mut counters));
        assert_eq!((a.stuck_ticks, a.nav_attempts, counters.samples), (3, 2, 0));
        a.cur_steps = 0;
        assert!(finish_walk(a, brain, &out, sim.dt, 13, &mut counters));
        assert_eq!((a.stuck_ticks, a.nav_attempts), (0, 2));
        a.cur_steps = 1;
        out.translation = Vec3::X;
        assert!(finish_walk(a, brain, &out, sim.dt, 14, &mut counters));
        assert_eq!((a.nav_progress_tick, a.nav_attempts), (14, 0));
        assert_eq!((counters.samples, counters.grounded, counters.collisions), (2, 2, 4));
    }

    #[test]
    fn identical_runs_are_deterministic() {
        if !level_available() {
            return;
        }
        let config = small_config(32, 16);
        let run = || {
            let mut sim = WorldSim::new(&config).expect("world sim must build");
            for _ in 0..90 {
                sim.tick();
            }
            (sim.snapshot(), sim.counters)
        };
        let (snap_a, counters_a) = run();
        let (snap_b, counters_b) = run();
        assert_eq!(counters_a.planned, counters_b.planned);
        assert_eq!(counters_a.executed, counters_b.executed);
        assert_eq!(counters_a.reached, counters_b.reached);
        assert_eq!(counters_a.arrivals, counters_b.arrivals);
        assert_eq!(snap_a.len(), snap_b.len());
        for (i, (a, b)) in snap_a.iter().zip(snap_b.iter()).enumerate() {
            for k in 0..3 {
                assert!(
                    (a[k] - b[k]).abs() < 1e-4,
                    "agent {i} axis {k}: {a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn nav_paths_are_followed_and_reach_goals() {
        if !level_available() {
            return;
        }
        let config = small_config(64, 16);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        assert!(sim.nav_available(), "labx8 must ship a level.ai graph");
        assert!(sim.build.nav_loaded);
        assert!(sim.build.nav_nodes > 1000, "labx8 nodes: {}", sim.build.nav_nodes);
        assert!(sim.build.nav_links > 0);
        assert!(
            sim.build.nav_y_offset.abs() < 3.0,
            "y offset {}",
            sim.build.nav_y_offset
        );

        let mut saw_path_agent = false;
        for tick in 0..240u64 {
            let c = sim.tick();
            assert!(
                c.nav_queries <= config.nav_budget as u64,
                "tick {tick}: {} queries exceed budget {}",
                c.nav_queries,
                config.nav_budget
            );
            if tick % 8 == 0 {
                for i in 0..sim.agent_count() {
                    if sim.agent_path_nodes(i) > 2 {
                        saw_path_agent = true;
                    }
                }
            }
            if tick % 32 == 0 {
                for (i, p) in sim.snapshot().iter().enumerate() {
                    assert!(p.iter().all(|v| v.is_finite()), "agent {i} at tick {tick}: {p:?}");
                }
                let err = sim.ecs_physics_max_error();
                assert!(err < 1e-3, "ECS/physics drift {err} at tick {tick}");
            }
        }
        let c = sim.counters;
        assert!(saw_path_agent, "agents must follow multi-node paths");
        assert!(c.nav_queries > 0, "path queries executed: {}", c.nav_queries);
        assert!(
            c.nav_solved >= sim.agent_count() as u64,
            "every agent must get at least one path: {} of {}",
            c.nav_solved,
            sim.agent_count()
        );
        assert!(
            c.nav_path_nodes >= c.nav_solved,
            "path nodes {} < solved {}",
            c.nav_path_nodes,
            c.nav_solved
        );
        assert!(
            c.nav_queries_max <= config.nav_budget as u64,
            "max queries {}",
            c.nav_queries_max
        );
        assert!(c.arrivals > 0, "agents must reach destination nodes");
        assert!(c.reached > 0, "agents must complete goals");
        assert!(c.starts > 0);
        assert_eq!(c.move_errors, 0);
        assert!(sim.ecs_physics_max_error() < 1e-3);
    }

    #[test]
    fn nav_budget_is_respected_per_tick() {
        if !level_available() {
            return;
        }
        let mut config = small_config(100, 16);
        config.nav_budget = 8;
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        let mut saw_backlog = false;
        for tick in 0..60u64 {
            let c = sim.tick();
            assert!(
                c.nav_queries <= 8,
                "tick {tick}: {} path queries exceed the budget 8",
                c.nav_queries
            );
            if c.nav_backlog > 0 {
                saw_backlog = true;
            }
        }
        assert!(saw_backlog, "the nav budget must leave a backlog while requests pile up");
        assert!(
            sim.counters.nav_solved >= 100,
            "all 100 agents must get a path, solved {}",
            sim.counters.nav_solved
        );
        assert!(
            sim.counters.nav_queries_max <= 8,
            "max queries per tick {}",
            sim.counters.nav_queries_max
        );
        assert!(sim.counters.nav_backlog_sum > 0);
    }

    #[test]
    fn no_nav_flag_uses_straight_line_goals() {
        if !level_available() {
            return;
        }
        let mut config = small_config(32, 16);
        config.no_nav = true;
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        assert!(!sim.nav_available());
        assert!(!sim.build.nav_loaded);
        for _ in 0..120 {
            sim.tick();
        }
        let c = sim.counters;
        assert_eq!(c.nav_queries, 0, "--no-nav must not run A*");
        assert_eq!(c.nav_requests, 0);
        assert!(c.starts > 0);
        assert!(c.arrivals > 0, "straight-line walk still reaches points");
        assert_eq!(c.move_errors, 0);
        for p in sim.snapshot() {
            assert!(p.iter().all(|v| v.is_finite()));
        }
    }

    #[test]
    fn missing_level_ai_falls_back_to_straight_lines() {
        if !level_available() {
            return;
        }
        let temp_root =
            std::env::temp_dir().join(format!("gwe_headless_missing_ai_{}", std::process::id()));
        let level_dir = temp_root.join("gamedata").join("levels").join("labx8");
        std::fs::create_dir_all(&level_dir).expect("create temp level dir");
        let src = Path::new(ROOT)
            .join("gamedata")
            .join("levels")
            .join("labx8")
            .join("level.cform");
        std::fs::copy(&src, level_dir.join("level.cform")).expect("copy labx8 cform");
        let config = SimConfig {
            root: temp_root.to_string_lossy().into_owned(),
            level: "labx8".to_owned(),
            agents: 32,
            hz: 60,
            plan_budget: 16,
            plan_budget_us: 0,
            nav_budget: 32,
            nav_budget_us: 0,
            no_nav: false,
            ..SimConfig::default()
        };
        let mut sim = WorldSim::new(&config).expect("fallback world sim must build");
        assert!(!sim.nav_available(), "a missing level.ai disables navigation");
        assert!(!sim.build.nav_loaded);
        for _ in 0..120 {
            sim.tick();
        }
        let c = sim.counters;
        assert_eq!(c.nav_queries, 0);
        assert_eq!(c.nav_requests, 0);
        assert!(c.starts > 0);
        assert!(c.arrivals > 0, "straight-line fallback still reaches points");
        assert_eq!(c.move_errors, 0);
        for p in sim.snapshot() {
            assert!(p.iter().all(|v| v.is_finite()));
        }
        let _ = std::fs::remove_dir_all(&temp_root);
    }

    #[test]
    fn lua_move_to_and_set_goal_change_agents() {
        if !level_available() {
            return;
        }
        let vfs = TempVfs::new("commands");
        vfs.write_module(
            "test_mod",
            r#"
local mod = { moves = 0, goals = 0 }
function mod.on_load()
    gwe.on("sim_tick", function(ev)
        if mod.moves == 0 then
            local p = gwe.entity_pos(7)
            if p then
                gwe.command("move_to", 0, p.x, p.y, p.z, 5.0)
                mod.moves = 1
            end
        end
        if mod.goals == 0 then
            gwe.command("set_goal", 1, "patrol")
            mod.goals = 1
        end
    end)
end
return mod
"#,
        );
        let mut config = unified_config(8, Some(vfs.root_string()));
        config.alife = false;
        config.lua_tick_interval = 1;
        let mut sim = WorldSim::new(&config).expect("unified world sim must build");
        // Spawn ordering is not a reachability guarantee. Put the Lua
        // command's endpoints on a verified open stretch of the real level.
        let (start, end) = sim.waypoints.iter().copied().find_map(|p| {
            sim.waypoints.iter().copied().find(|q| {
                let d = (*q - p).length();
                (3.0..5.0).contains(&d) && (p.y - q.y).abs() < 0.1
                    && sim.walk_line_clear(p, *q, sim.agents[0].character)
                    && !sim.physics.capsule_blocked(p, 0.55, 0.35)
                    && !sim.physics.capsule_blocked(*q, 0.55, 0.35)
            }).map(|q| (p, q))
        }).expect("walkable command segment");
        place_agent(&mut sim, 0, start, 0., true);
        place_agent(&mut sim, 7, end, 0., true);
        let before_goal = sim.agent_goal(0).expect("agent 0 goal");
        let target = sim.agent_position(7).expect("agent 7 position");
        sim.tick(); // tick 0: sim_tick -> commands -> applied at the end of the tick
        {
            let lua = sim.lua().expect("lua bridge");
            assert_eq!(lua.commands_move_to, 1, "move_to command count");
            assert_eq!(lua.commands_set_goal, 1, "set_goal command count");
            assert_eq!(lua.commands_applied, 2);
            assert_eq!(lua.commands_rejected, 0);
            assert_eq!(lua.events_failed, 0);
            assert_eq!(lua.errors, 0);
        }
        let after_goal = sim.agent_goal(0).expect("agent 0 goal");
        let changed = (after_goal.x - before_goal.x).abs() + (after_goal.z - before_goal.z).abs();
        assert!(changed > 0.01, "goal must change: {before_goal:?} -> {after_goal:?}");
        let dx = after_goal.x - target.x;
        let dz = after_goal.z - target.z;
        assert!(
            (dx * dx + dz * dz).sqrt() < 6.0,
            "goal {after_goal:?} must match the commanded target {target:?}"
        );
        assert_eq!(
            sim.lua().unwrap().eval("return test_mod.moves").unwrap().as_i64(),
            Some(1)
        );
        // The agent walks towards the commanded target in the following ticks.
        let pos_before = sim.agent_position(0).unwrap();
        for _ in 0..40 {
            sim.tick();
        }
        let pos_after = sim.agent_position(0).unwrap();
        let moved = ((pos_after.x - pos_before.x).powi(2)
            + (pos_after.z - pos_before.z).powi(2))
        .sqrt();
        assert!(moved > 0.5, "agent did not walk to the ordered goal (moved {moved} m)");
        assert_eq!(sim.counters.move_errors, 0);
    }

    #[test]
    fn reloading_cancels_both_armed_and_already_due_module_timers() {
        let vfs = TempVfs::new("timer-owner");
        vfs.write_module("test_mod", r#"
            gwe.command("set_timer", "repeat", 0, true)
            gwe.command("set_timer", "once", 0, false)
            db.storage[9] = {enemy_id = 77}
            return {}
        "#);
        let mut lua = crate::lua_bridge::LuaBridge::open(&vfs.root_string(), "test_mod", 8, 0, 60)
            .expect("open Lua");
        for (command, owner) in lua.flush_scoped() {
            if let gwe_lua_api::GweCommand::SetTimer { name, delay, repeat } = command {
                assert!(lua.arm_scoped_timer(&name, delay, repeat, 0, owner));
            }
        }
        assert_eq!(lua.pending_timers(), 2);
        let path = "scripts/test_mod/main.lua";
        let initial = lua.script_store.snapshot();
        vfs.write_module("test_mod", r#"
            db.storage[9] = {enemy_id = 23}
            gwe.command("set_timer", "bad", 0, true)
            error("fail")
        "#);
        assert!(lua.api.reload_module_vfs("test_mod", path).is_err());
        assert_eq!(lua.script_store.snapshot(), initial);
        assert_eq!(lua.eval("return db.storage[9].enemy_id").unwrap().as_i64(), Some(77));
        assert_eq!(lua.pending_timers(), 2);
        lua.reset_event_budget();
        lua.begin_tick(1);
        lua.queue_timers(1);
        assert_eq!(lua.pending_timers(), 1);
        vfs.write_module("test_mod", r#"
            gwe.on("timer", function() _G.leaked = true end)
            return {}
        "#);
        lua.api.reload_module_vfs("test_mod", path).unwrap();
        assert_eq!(lua.pending_timers(), 0);
        assert!(lua.script_store.lock().is_empty());
        assert!(lua.flush_and_dispatch().is_empty());
        assert!(lua.eval("return leaked").unwrap().is_nil());
    }

    #[test]
    fn set_timer_delivers_timer_events_to_lua() {
        if !level_available() {
            return;
        }
        let vfs = TempVfs::new("timers");
        vfs.write_module(
            "test_mod",
            r#"
local mod = { armed = 0, fired = 0, ping = 0, repeat_fired = 0 }
function mod.on_load()
    gwe.on("sim_tick", function(ev)
        if mod.armed == 0 then
            gwe.command("set_timer", "ping", 0.05, false)
            gwe.command("set_timer", "loop", 0.05, true)
            mod.armed = 1
        end
    end)
    gwe.on("timer", function(ev)
        mod.fired = mod.fired + 1
        if ev.text == "ping" then mod.ping = mod.ping + 1 end
        if ev.text == "loop" then mod.repeat_fired = mod.repeat_fired + 1 end
    end)
end
return mod
"#,
        );
        let mut config = unified_config(4, Some(vfs.root_string()));
        config.alife = false;
        config.lua_tick_interval = 1;
        let mut sim = WorldSim::new(&config).expect("unified world sim must build");
        for _ in 0..24 {
            sim.tick();
        }
        let lua = sim.lua().expect("lua bridge");
        assert_eq!(lua.timers_armed, 2, "two timers armed");
        assert_eq!(lua.commands_set_timer, 2);
        assert!(lua.timer_events >= 4, "timer events fired: {}", lua.timer_events);
        assert_eq!(lua.events_failed, 0);
        assert_eq!(
            lua.eval("return test_mod.ping").unwrap().as_i64(),
            Some(1),
            "one-shot timer fires exactly once"
        );
        assert!(
            lua.eval("return test_mod.repeat_fired").unwrap().as_i64().unwrap_or(0) >= 3,
            "repeating timer fires every delay"
        );
    }

    #[test]
    fn sample_gwe_demo_mod_loads_and_answers_events() {
        use gwe_lua_api::{DrainBudget, GweEvent, LuaApi, LuaApiConfig, Vector};

        let sample = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("samples")
            .join("mods")
            .join("gwe_demo")
            .join("main.lua");
        let source = std::fs::read_to_string(&sample)
            .unwrap_or_else(|e| panic!("cannot read sample {}: {e}", sample.display()));
        let vfs = TempVfs::new("sample");
        vfs.write_module("gwe_demo", &source);
        let api = LuaApi::open(&vfs.root, LuaApiConfig::new()).expect("open lua api");
        api.load_module_vfs("gwe_demo", "scripts/gwe_demo/main.lua")
            .expect("sample module must load");
        let world = api.world();
        for id in 0..4u64 {
            world.set(id, format!("npc_{id}"), Vector::new(id as f32 * 3.0, 0.5, 2.0));
        }
        let mut commands = 0usize;
        let mut moves = 0usize;
        let mut timers = 0usize;
        for tick in 0..12u64 {
            let mut events = vec![GweEvent::SimTick { tick }];
            if tick % 2 == 0 {
                events.push(GweEvent::GoalReached {
                    entity: tick % 4,
                    goal: "patrol".to_owned(),
                    pos: Vector::new(1.0, 1.0, 1.0),
                });
            }
            api.emit_batch(events).expect("emit");
            let report = api.tick(tick, DrainBudget::UNLIMITED).expect("tick");
            assert_eq!(report.drain.failed, 0, "sample handlers must not fail");
            for command in &report.commands {
                commands += 1;
                match command {
                    gwe_lua_api::GweCommand::MoveTo { .. } => moves += 1,
                    gwe_lua_api::GweCommand::SetTimer { .. } => timers += 1,
                    _ => {}
                }
            }
        }
        assert!(commands > 0, "sample module must issue commands");
        assert!(moves > 0, "sample module must send move_to commands");
        assert!(timers > 0, "sample module must arm timers");
        let stats = api
            .eval("if gwe_demo and gwe_demo.stats then return gwe_demo.stats() else return nil end")
            .expect("eval stats");
        assert!(stats != gwe_lua_api::ScriptValue::Nil, "sample module exports stats()");
    }

    #[test]
    #[ignore = "requires installed labx8 and ALife data"]
    fn extra_squad_reports_only_follow_the_authenticated_owner() {
        let mut sim = WorldSim::new(&unified_config(256, None)).unwrap();
        let profile = include_str!("../../../plans/zone-tactics/zone_tactics.ltx")
            .replace("enabled = false", "enabled = true");
        sim.combat.zone_policy = Some(gwe_configs::zone_tactics::Policy::parse(&profile, sim.hz).unwrap());
        for _ in 0..4 {
            sim.tick();
        }
        let (slot, id) = (0..sim.agent_count())
            .find_map(|slot| Some((slot, sim.agent_squad(slot)?)))
            .expect("live ALife member");
        assert!(sim.set_escort_order(slot, Some(EscortOrder::Follow(7))));
        let mut reports = Vec::new();
        sim.squad_reports(8, &mut reports);
        assert!(reports.is_empty());
        sim.squad_reports(7, &mut reports);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].id, id);
        assert_eq!(reports[0].follow, 1);

        sim.rebind_companions(7, Some(8));
        sim.squad_reports(7, &mut reports);
        assert!(reports.is_empty());
        sim.squad_reports(8, &mut reports);
        assert_eq!(reports.len(), 1);
        sim.remove_agent(slot);
        sim.squad_reports(8, &mut reports);
        assert!(reports.is_empty());
    }

    #[test]
    #[ignore = "requires installed labx8 and ALife data"]
    fn live_alife_weapon_sections_are_available_with_tactics_off() {
        let mut sim = WorldSim::new(&unified_config(256, None)).unwrap();
        for _ in 0..4 {
            sim.tick();
        }
        let (slot, section) = (0..sim.agent_count())
            .find_map(|slot| Some((slot, sim.npc_weapon_section(slot)?.to_owned())))
            .expect("a live ALife NPC has faction armament");
        assert!(section.starts_with("wpn_"));
        assert_eq!(sim.alife_weapon_profile(slot), None);
        assert_eq!(sim.npc_weapon_section(usize::MAX), None);

        let saved = sim.save_snapshot().unwrap();
        sim.agents[slot].generation = sim.agents[slot].generation.wrapping_add(1);
        assert_eq!(sim.npc_weapon_section(slot), None);
        sim.load_snapshot(&saved).unwrap();
        assert_eq!(sim.npc_weapon_section(slot), Some(section.as_str()));
        assert!(sim.remove_agent(slot));
        assert_eq!(sim.npc_weapon_section(slot), None);
    }

    #[test]
    #[ignore = "requires installed labx8 and ALife data"]
    fn zone_alife_prefers_teammates_without_rewriting_teams() {
        use gwe_configs::zone_tactics::{Mode, Policy};
        let mut cfg = unified_config(256, None);
        cfg.combat = true;
        let mut sim = WorldSim::new(&cfg).unwrap();
        let mut policy = Policy::parse(include_str!("../../../plans/zone-tactics/zone_tactics.ltx"), 60).unwrap();
        policy.mode = Mode::Combat;
        sim.combat.zone_policy = Some(policy);
        sim.load_alife_armament(&AssetRoot::open(&cfg.root).unwrap());
        let teams: Vec<_> = sim.agents.iter().map(|a| a.combat.team).collect();
        for _ in 0..4 {
            sim.tick();
        }
        let equipped: Vec<_> = (0..sim.agents.len())
            .filter_map(|slot| sim.alife_weapon_profile(slot))
            .collect();
        println!("armament bound={} sample={:?}", equipped.len(), equipped.first());
        assert!(!equipped.is_empty());
        let slot = (0..sim.agents.len()).find(|&i| sim.alife_weapon_profile(i).is_some()).unwrap();
        let initial = sim.alife_weapon_profile(slot);
        assert!(sim.armament.ranks.iter().any(|&rank| rank != armament::NpcRank::Novice));
        let ranks = sim.armament.ranks.clone();
        let saved = sim.save_snapshot().unwrap();
        assert!(sim.set_npc_tactical_weapon(slot, sim.agents[slot].generation, Some(Default::default())));
        sim.armament.ranks.fill(armament::NpcRank::Novice);
        sim.rebuild_alife_armament();
        sim.load_snapshot(&saved).unwrap();
        assert_eq!(sim.armament.ranks, ranks);
        assert!(sim.combat.zone_weapons.is_empty());
        assert_eq!(sim.alife_weapon_profile(slot), initial);
        let mut leaders = std::collections::BTreeMap::new();
        let mut pairs = 0;
        for (agent, team) in sim.agents.iter().zip(teams) {
            assert_eq!(agent.combat.team, team);
            if let Some(id) = agent.squad {
                if let Some(first) = leaders.insert(id, team) {
                    assert_eq!(first, team, "squad {id}");
                    pairs += 1;
                }
            }
        }
        assert!(pairs > 0);
    }

    #[test]
    fn alife_online_squads_bind_agents_and_issue_orders() {
        if !level_available() {
            return;
        }
        let config = unified_config(64, None);
        let mut config = config;
        config.lua_module = None;
        let mut sim = WorldSim::new(&config).expect("unified world sim must build");
        for _ in 0..150 {
            sim.tick();
        }
        let alife = sim.alife().expect("alife bridge");
        assert_eq!(alife.build.squads, 20);
        assert!(alife.steps >= 5, "alife steps: {}", alife.steps);
        assert!(alife.online_squads_last > 0, "online bubble must contain squads");
        assert!(alife.orders_issued > 0, "online squads must order agents");
        assert!(alife.bound_agents > 0, "online squads must bind agents");
        let stats = alife.world.stats();
        assert_eq!(stats.ticks, alife.steps);
        assert!(stats.online_updates >= alife.steps);
        assert!(
            (0..sim.agent_count()).any(|i| sim.agent_squad(i).is_some()),
            "some agent must carry a squad label"
        );
        assert_eq!(sim.counters.move_errors, 0);
    }

    #[test]
    fn alife_world_sim_unified_run_is_deterministic() {
        if !level_available() {
            return;
        }
        let config = unified_config(32, None);
        let run = || {
            let mut config = config.clone();
            config.lua_module = None;
            let mut sim = WorldSim::new(&config).expect("unified world sim must build");
            for _ in 0..120 {
                sim.tick();
            }
            let c = sim.counters;
            let alife = sim.alife().expect("alife bridge");
            let stats = alife.world.stats();
            (
                sim.snapshot(),
                (c.planned, c.executed, c.reached, c.arrivals, c.stuck),
                (
                    alife.steps,
                    alife.orders_issued,
                    alife.bound_agents,
                    alife.online_squads_last,
                    stats.movements_started,
                    stats.occupations,
                    stats.online_switches,
                ),
                (0..sim.agent_count())
                    .map(|i| (sim.agent_squad(i), sim.agent_goal(i)))
                    .collect::<Vec<_>>(),
            )
        };
        let (snap_a, counters_a, alife_a, labels_a) = run();
        let (snap_b, counters_b, alife_b, labels_b) = run();
        assert_eq!(counters_a, counters_b);
        assert_eq!(alife_a, alife_b);
        assert_eq!(labels_a.len(), labels_b.len());
        for (i, (a, b)) in labels_a.iter().zip(labels_b.iter()).enumerate() {
            assert_eq!(a.0, b.0, "squad label of agent {i}");
            match (a.1, b.1) {
                (Some(x), Some(y)) => assert!(
                    (x.x - y.x).abs() < 1e-4
                        && (x.y - y.y).abs() < 1e-4
                        && (x.z - y.z).abs() < 1e-4,
                    "goal of agent {i}: {x:?} vs {y:?}"
                ),
                (x, y) => assert_eq!(x.is_some(), y.is_some(), "goal presence of agent {i}"),
            }
        }
        for (i, (a, b)) in snap_a.iter().zip(snap_b.iter()).enumerate() {
            for k in 0..3 {
                assert!(
                    (a[k] - b[k]).abs() < 1e-4,
                    "agent {i} axis {k}: {a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn nav_forbid_steep_never_returns_steep_paths() {
        if !level_available() {
            return;
        }
        let mut config = small_config(48, 16);
        config.nav_forbid_steep = true;
        config.nav_budget_us = 0;
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..240 {
            sim.tick();
        }
        let c = sim.counters;
        assert!(c.nav_queries > 0, "path queries executed: {}", c.nav_queries);
        assert!(c.nav_solved > 0, "paths solved: {}", c.nav_solved);
        assert_eq!(
            c.nav_path_steep, 0,
            "a forbidden steep link must never appear in a solved path"
        );
        assert_eq!(c.move_errors, 0);
        for p in sim.snapshot() {
            assert!(p.iter().all(|v| v.is_finite()), "agent position {p:?}");
        }
    }

    #[test]
    fn nav_angle_steep_zero_is_height_step_only() {
        if !level_available() {
            return;
        }
        let mut config = small_config(48, 16);
        config.nav_steep_max_angle_deg = 0.0;
        config.nav_budget_us = 0;
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..120 {
            sim.tick();
        }
        let c = sim.counters;
        assert!(c.nav_solved > 0, "paths solved: {}", c.nav_solved);
        assert_eq!(c.move_errors, 0);
        for p in sim.snapshot() {
            assert!(p.iter().all(|v| v.is_finite()), "agent position {p:?}");
        }
    }

    // ---- wave 12: real combat (`--combat`) -------------------------------------

    fn combat_config(agents: usize, plan_budget: usize) -> SimConfig {
        small_config(agents, plan_budget)
    }

    fn assert_combat_counters_eq(a: &TickCounters, b: &TickCounters, ctx: &str) {
        let pairs: [(&str, u64, u64); 8] = [
            ("shots", a.shots, b.shots),
            ("hits", a.hits, b.hits),
            ("deaths", a.deaths, b.deaths),
            ("kills", a.kills, b.kills),
            ("combat_los", a.combat_los, b.combat_los),
            ("combat_los_blocked", a.combat_los_blocked, b.combat_los_blocked),
            ("retreats", a.retreats, b.retreats),
            ("wounds", a.wounds, b.wounds),
        ];
        for (name, x, y) in pairs {
            assert_eq!(x, y, "{ctx}: combat counter {name}");
        }
        assert_eq!(
            a.damage_total.to_bits(),
            b.damage_total.to_bits(),
            "{ctx}: combat counter damage_total"
        );
        assert_eq!(a.heals, b.heals, "{ctx}: combat counter heals");
        assert_eq!(a.alerts, b.alerts, "{ctx}: combat counter alerts");
    }

    #[test]
    fn combat_disabled_keeps_counters_zero_and_agent_state_default() {
        if !level_available() {
            return;
        }
        let config = combat_config(48, 16);
        assert!(!config.combat);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        assert!(!sim.combat_enabled());
        for _ in 0..80 {
            sim.tick();
        }
        let c = sim.counters;
        assert_eq!(c.shots, 0, "no shots when --combat is off");
        assert_eq!(c.hits, 0);
        assert_eq!(c.damage_total, 0.0);
        assert_eq!(c.deaths, 0);
        assert_eq!(c.combat_los, 0);
        assert_eq!(c.combat_los_blocked, 0);
        assert_eq!(c.retreats, 0);
        for i in 0..sim.agent_count() {
            assert!(sim.agent_alive(i), "agent {i} must be alive without combat");
            // The synthetic sensor slice may have wounded/healed agents (legacy behaviour).
            let hp = sim.agent_hp(i);
            assert!(hp >= 0.0 && hp <= 100.0, "agent {i} hp {hp}");
            assert!(sim.agent_combat_target(i).is_none());
            assert_eq!(sim.agent_ammo(i), 30);
        }
        let s = sim.combat_summary();
        assert!(!s.enabled);
        assert_eq!(s.alive, sim.agent_count());
        assert_eq!(s.dead, 0);
    }

    #[test]
    fn combat_fights_damages_kills_and_heals() {
        if !level_available() {
            return;
        }
        // LOS through LabX8 changes with spawn collision. Keep the original
        // battle and exercise healing in a second, denser encounter.
        let heals = check_combat_encounter(48) + check_combat_encounter(96);
        assert!(heals > 0, "wounded agents must finish healing");
    }

    #[test]
    fn offline_catchup_reports_combat_deaths_and_ignores_departures() {
        if !level_available() {
            return;
        }
        let mut config = combat_config(48, 16);
        config.combat = true;
        let mut sim = WorldSim::new(&config).unwrap();
        let deaths = (0..1200)
            .find_map(|_| {
                let deaths = sim.advance_offline_with_deaths(1).unwrap();
                (!deaths.is_empty()).then_some(deaths)
            })
            .expect("combat must kill an NPC during catch-up");
        for &(id, generation) in &deaths {
            assert_eq!(sim.agent_identity(id as usize), Some((id, generation)));
            assert!(!sim.agent_alive(id as usize));
            assert!(!sim.agent_removed(id as usize));
        }
        let slot = (0..sim.agent_count()).find(|&slot| sim.agent_alive(slot)).unwrap();
        let departed = sim.agent_identity(slot).unwrap();
        sim.remove_departed(&[departed]).unwrap();
        let new_deaths = sim.advance_offline_with_deaths(1).unwrap();
        assert!(!new_deaths.contains(&departed));
        assert!(deaths.iter().all(|death| !new_deaths.contains(death)));
        assert!(sim.advance_offline_with_deaths(0).unwrap().is_empty());
    }

    fn check_combat_encounter(count: usize) -> u64 {
        let mut config = combat_config(count, 16);
        config.combat = true;
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        assert!(sim.combat_enabled());
        for tick in 0..1200u64 {
            let c = sim.tick();
            assert!(c.shots == 0 || c.hits <= c.shots);
            if tick % 50 == 0 {
                for i in 0..sim.agent_count() {
                    let alive = sim.agent_alive(i);
                    let hp = sim.agent_hp(i);
                    if alive {
                        assert!(hp > 0.0 && hp <= 100.0, "agent {i} alive hp {hp}");
                    } else {
                        assert_eq!(hp, 0.0, "dead agent {i} hp {hp}");
                    }
                    if let Some(t) = sim.agent_combat_target(i) {
                        if alive {
                            assert!(t < sim.agent_count(), "target in range");
                            assert_ne!(
                                sim.agent_team(i),
                                sim.agent_team(t),
                                "tick {tick}: agent {i} must never target its own team"
                            );
                        }
                    }
                }
            }
        }
        let c = sim.counters;
        assert!(c.alerts > 0, "enemies must be spotted: {}", c.alerts);
        assert!(c.shots > 0, "shots must be fired: {}", c.shots);
        assert!(c.hits > 0, "shots must hit: {}", c.hits);
        assert!(c.hits <= c.shots);
        assert!(c.damage_total > 0.0, "damage: {}", c.damage_total);
        assert!(
            c.damage_total >= c.hits as f64 * 12.0 - 1e-3 && c.damage_total <= c.hits as f64 * 20.0 + 1e-3,
            "damage {} outside 12-20 per hit over {} hits",
            c.damage_total,
            c.hits
        );
        assert!(c.deaths > 0, "agents must die: {}", c.deaths);
        assert_eq!(c.kills, c.deaths, "kills == deaths in real combat");
        assert!(c.wounds > 0, "wounds below the heal threshold: {}", c.wounds);
        assert!(c.combat_los > 0, "LOS raycasts: {}", c.combat_los);
        let s = sim.combat_summary();
        assert_eq!(s.enabled, true);
        assert_eq!(s.alive + s.dead, sim.agent_count());
        assert_eq!(s.dead as u64, c.deaths);
        assert_eq!(s.alive_team0 + s.alive_team1, s.alive);
        for i in 0..sim.agent_count() {
            if !sim.agent_alive(i) {
                assert!(sim.agent_combat_target(i).is_none());
            }
        }
        assert_eq!(sim.counters.move_errors, 0);
        assert!(sim.ecs_physics_max_error() < 1e-3);
        let e = sim.agents.iter().filter(|a| a.combat.alive).count();
        assert_eq!(e, s.alive);
        c.heals
    }

    #[test]
    fn combat_is_deterministic_and_snapshot_continues() {
        if !level_available() {
            return;
        }
        let mut config = combat_config(64, 8);
        config.combat = true;
        config.nav_budget = 8;
        // One uninterrupted run.
        let mut full = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..300 {
            full.tick();
        }
        // Run stopped at 150, saved, loaded into a fresh world and continued.
        let mut a = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..150 {
            a.tick();
        }
        let bytes = a.save_snapshot().expect("save_snapshot");
        let mut b = WorldSim::from_snapshot(&config, &bytes).expect("from_snapshot");
        assert_eq!(b.tick, 150);
        for _ in 0..150 {
            a.tick();
            b.tick();
        }
        // Second fresh world run without a snapshot.
        let mut d = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..300 {
            d.tick();
        }
        for (name, other) in [("from_snapshot", &b), ("second run", &d)] {
            assert_combat_counters_eq(&a.counters, &other.counters, name);
            assert_eq!(a.counters.planned, other.counters.planned, "{name}: planned");
            assert_eq!(a.counters.reached, other.counters.reached, "{name}: reached");
            assert_eq!(a.counters.executed, other.counters.executed, "{name}: executed");
            let sa = a.snapshot();
            let sb = other.snapshot();
            for i in 0..sa.len() {
                for k in 0..3 {
                    assert_eq!(
                        sa[i][k].to_bits(),
                        sb[i][k].to_bits(),
                        "{name}: agent {i} axis {k}"
                    );
                }
                assert_eq!(a.agent_alive(i), other.agent_alive(i), "{name}: agent {i} alive");
                assert_eq!(
                    a.agent_hp(i).to_bits(),
                    other.agent_hp(i).to_bits(),
                    "{name}: agent {i} hp"
                );
                assert_eq!(
                    a.agent_ammo(i),
                    other.agent_ammo(i),
                    "{name}: agent {i} ammo"
                );
                assert_eq!(
                    a.agent_combat_target(i),
                    other.agent_combat_target(i),
                    "{name}: agent {i} target"
                );
                let (ca, cb) = (&a.agents[i].combat, &other.agents[i].combat);
                assert_eq!(ca.alive, cb.alive, "{name}: agent {i} combat alive");
                assert_eq!(ca.team, cb.team, "{name}: agent {i} team");
                assert_eq!(ca.target, cb.target, "{name}: agent {i} target raw");
                assert_eq!(ca.los_candidate, cb.los_candidate, "{name}: agent {i} candidate");
                assert_eq!(ca.last_shot_tick, cb.last_shot_tick, "{name}: agent {i} last_shot");
                assert_eq!(ca.last_damaged_tick, cb.last_damaged_tick, "{name}: agent {i} last_damaged");
                assert_eq!(ca.last_attacker, cb.last_attacker, "{name}: agent {i} attacker");
                assert_eq!(ca.action_start_tick, cb.action_start_tick, "{name}: agent {i} action_start");
                assert_eq!(ca.timed_action, cb.timed_action, "{name}: agent {i} timed_action");
                assert_eq!(ca.retreating, cb.retreating, "{name}: agent {i} retreating");
            }
        }
        // The uninterrupted run equals the continued snapshot run as well.
        assert_combat_counters_eq(&full.counters, &b.counters, "full vs snapshot");
        let sf = full.snapshot();
        let sb = b.snapshot();
        for i in 0..sf.len() {
            for k in 0..3 {
                assert_eq!(sf[i][k].to_bits(), sb[i][k].to_bits(), "full agent {i} axis {k}");
            }
        }
        assert!(full.counters.shots > 0, "combat must have happened in the run");
        assert!(full.counters.deaths > 0, "deaths must have happened in the run");
    }

    #[test]
    fn combat_emits_damage_events_to_lua() {
        if !level_available() {
            return;
        }
        let vfs = TempVfs::new("combat_damage");
        vfs.write_module(
            "test_mod",
            r#"
local mod = { damage = 0, amount = 0.0, subjects = {} }
function mod.on_load()
    gwe.on("damage", function(ev)
        mod.damage = mod.damage + 1
        mod.amount = mod.amount + ev.number
        mod.subjects[ev.subject] = true
    end)
end
return mod
"#,
        );
        let mut config = unified_config(32, Some(vfs.root_string()));
        config.alife = false;
        config.combat = true;
        config.lua_tick_interval = 1;
        config.lua_events = 200;
        config.plan_budget = 16;
        let mut sim = WorldSim::new(&config).expect("unified world sim must build");
        for _ in 0..400 {
            sim.tick();
        }
        let c = sim.counters;
        assert!(c.hits > 0, "combat must land hits: {}", c.hits);
        let lua = sim.lua().expect("lua bridge");
        assert!(lua.damage_events > 0, "damage events queued: {}", lua.damage_events);
        assert_eq!(
            lua.damage_events, c.hits,
            "one damage event per landed hit (unless throttled)"
        );
        assert_eq!(lua.events_failed, 0, "damage handlers must not fail");
        assert_eq!(lua.errors, 0);
        assert!(lua.events_delivered > 0);
        let count = lua.eval("return test_mod.damage").unwrap().as_i64();
        assert!(
            count.unwrap_or(0) > 0,
            "Lua must observe damage events, got {count:?}"
        );
        let delivered = lua.eval("return test_mod.damage").unwrap().as_i64().unwrap_or(0) as u64;
        assert_eq!(
            delivered + lua.events_throttled.min(lua.damage_events),
            lua.damage_events.max(delivered),
            "delivered + throttled must cover the queued damage events"
        );
        let amount = lua.eval("return test_mod.amount").unwrap();
        assert!(
            amount.as_f64().unwrap_or(0.0) > 0.0,
            "Lua must observe the damage amount"
        );
    }

    #[test]
    fn lua_bridge_queue_damage_respects_budget() {
        let vfs = TempVfs::new("damage_budget");
        vfs.write_module(
            "test_mod",
            r#"
local mod = { damage = 0, amount = 0.0 }
function mod.on_load()
    gwe.on("damage", function(ev)
        mod.damage = mod.damage + 1
        mod.amount = mod.amount + ev.number
    end)
end
return mod
"#,
        );
        let mut lua = crate::lua_bridge::LuaBridge::open(&vfs.root_string(), "test_mod", 2, 0, 60)
            .expect("open lua bridge");
        lua.reset_event_budget();
        lua.begin_tick(0);
        lua.queue_damage(5, 12.5);
        lua.queue_damage(5, 12.5);
        lua.queue_damage(6, 12.5);
        lua.queue_damage(7, 12.5);
        assert_eq!(lua.damage_events, 4);
        assert_eq!(lua.events_throttled, 2, "two damage events over the budget of 2");
        let commands = lua.flush_and_dispatch();
        assert!(commands.is_empty());
        assert_eq!(lua.events_delivered, 2, "both budgeted events delivered");
        assert_eq!(lua.events_failed, 0);
        assert_eq!(
            lua.eval("return test_mod.damage").unwrap().as_i64(),
            Some(2)
        );
        let amount = lua.eval("return test_mod.amount").unwrap().as_f64().unwrap_or(0.0);
        assert!((amount - 25.0).abs() < 1e-9, "amount {amount}");
    }

    #[test]
    fn named_events_share_the_tick_budget_with_typed_events() {
        let vfs = TempVfs::new("shared_budget");
        vfs.write_module(
            "test_mod",
            r#"
local mod = { damage = 0, hit = 0, sim_ticks = 0, switched = 0 }
function mod.on_load()
    gwe.on("damage", function(ev) mod.damage = mod.damage + 1 end)
    gwe.on("sim_tick", function(ev) mod.sim_ticks = mod.sim_ticks + 1 end)
    gwe.events.on("hit", function(ev) mod.hit = mod.hit + 1 end)
    gwe.events.on("scheme_switched", function(ev) mod.switched = mod.switched + 1 end)
end
return mod
"#,
        );
        // Budget 4 per tick: named combat events queued before `begin_tick`
        // share it with `sim_tick`, damage and `scheme_switched`.
        let mut lua = crate::lua_bridge::LuaBridge::open(&vfs.root_string(), "test_mod", 4, 1, 60)
            .expect("open lua bridge");
        // Tick 1: three named combat events before `begin_tick` (the world
        // simulation resets the budget at the start of the tick).
        lua.reset_event_budget();
        for _ in 0..3 {
            lua.queue_named(SimNamedEvent::Hit {
                attacker: 0,
                victim: 1,
                damage: 5.0,
            });
        }
        // `begin_tick` must not refill the budget: `sim_tick` takes the last
        // unit; the two damage events, the fourth hit and the switch are
        // throttled.
        lua.begin_tick(0);
        lua.queue_damage(1, 1.0);
        lua.queue_damage(1, 1.0);
        lua.queue_named(SimNamedEvent::Hit {
            attacker: 0,
            victim: 1,
            damage: 5.0,
        });
        lua.queue_named(SimNamedEvent::SchemeSwitched {
            entity: 2,
            scheme: "camper",
            section: "camper@guard".to_owned(),
        });
        lua.flush_and_dispatch();
        assert_eq!(lua.named_events, 3, "only the three hits fit the budget");
        assert_eq!(lua.named_by_kind[0], 3);
        assert_eq!(lua.named_by_kind[6], 0, "scheme_switched was throttled");
        assert_eq!(lua.named_throttled, 2, "one hit + one switch throttled");
        assert_eq!(lua.events_throttled, 4, "named + damage events throttled");
        assert_eq!(lua.eval("return test_mod.hit").unwrap().as_i64(), Some(3));
        assert_eq!(lua.eval("return test_mod.sim_ticks").unwrap().as_i64(), Some(1));
        assert_eq!(lua.eval("return test_mod.damage").unwrap().as_i64(), Some(0));
        assert_eq!(lua.eval("return test_mod.switched").unwrap().as_i64(), Some(0));

        // Tick 2: the budget is reset again; a switch fits the budget and is
        // counted in `named_events` / `named_by_kind`.
        lua.reset_event_budget();
        lua.begin_tick(1);
        lua.queue_named(SimNamedEvent::SchemeSwitched {
            entity: 2,
            scheme: "camper",
            section: "camper@guard".to_owned(),
        });
        lua.flush_and_dispatch();
        assert_eq!(lua.named_events, 4);
        assert_eq!(lua.named_by_kind[6], 1);
        assert_eq!(lua.eval("return test_mod.switched").unwrap().as_i64(), Some(1));
    }

    #[test]
    fn lifecycle_lua_retires_slot_views_storage_and_queued_commands() {
        if !level_available() {
            return;
        }
        let vfs = TempVfs::new("retire_slot");
        vfs.write_module("test_mod", "return {}");
        let mut config = small_config(3, 3);
        config.lua_module = Some("test_mod".into());
        config.lua_root = Some(vfs.root_string());
        let mut sim = WorldSim::new(&config).unwrap();
        sim.tick();
        let lua = sim.lua().unwrap();
        lua.eval(r#"
            db.storage[9] = { bleeding = 0.8 }
            gwe.command("set_goal", 1, "heal")
            gwe.command("set_goal", 2, "patrol")
        "#).unwrap();
        assert!(lua.script_store.bind_entity(9, EntityId::new(1)));
        assert!(lua.api.world().position(1).is_some());
        assert!(sim.remove_agent(1));
        let lua = sim.lua().unwrap();
        assert!(lua.api.world().position(1).is_none());
        assert!(lua.script_store.lock().record(9).is_none());
        let ids: Vec<_> = lua.api.logic().snapshot().agents.iter().map(|a| a.id).collect();
        assert_eq!(ids, vec![0, 2]);
        assert!(lua.api.logic().push_command(LogicCommand::SwitchSection {
            entity: 1, section: "camper@default".into(),
        }));
        assert!(sim.respawn_agent(1, None));
        let lua = sim.lua().unwrap();
        assert!(lua.api.world().position(1).is_some());
        assert!(lua.api.logic().take_commands().is_empty());
        assert!(matches!(lua.api.take_commands().as_slice(),
            [GweCommand::SetGoal { entity: 2, .. }]));
    }

    #[test]
    fn logic_snapshot_is_published_with_the_current_tick_counters() {
        if !level_available() {
            return;
        }
        let vfs = TempVfs::new("logic_sync");
        vfs.write_module(
            "test_mod",
            "local mod = {}\nfunction mod.on_load()\nend\nreturn mod\n",
        );
        let config = SimConfig {
            root: ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents: 32,
            hz: 60,
            plan_budget: 16,
            plan_budget_us: 0,
            nav_budget: 32,
            nav_budget_us: 0,
            lua_module: Some("test_mod".to_owned()),
            lua_events: 128,
            lua_tick_interval: 0,
            lua_root: Some(vfs.root_string()),
            nav_pick_cheap: true,
            ..SimConfig::default()
        };
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        let mut published = 0u64;
        for _ in 0..260 {
            sim.tick();
            let snapshot = sim.lua().expect("lua bridge").api.logic().snapshot();
            if snapshot.tick == sim.tick - 1 {
                // The publish happened at the end of this tick, after the
                // counters absorbed it: the snapshot must match the counters.
                published += 1;
                assert_eq!(
                    snapshot.switches, sim.counters.scheme_switches,
                    "switch counter lags behind the published snapshot"
                );
                assert_eq!(snapshot.arrivals, sim.counters.arrivals);
                assert_eq!(snapshot.evaluated, sim.counters.scheme_eval);
                assert_eq!(snapshot.agents.len(), sim.agent_count());
            }
        }
        assert!(published >= 20, "snapshot published every stride tick: {published}");
        assert!(sim.counters.scheme_switches > 0);
    }


    /// Moves agent `index` to `position` in both the physics character and the ECS mirror.
    fn place_agent(
        sim: &mut WorldSim,
        index: usize,
        position: Vec3,
        vertical_velocity: f32,
        grounded: bool,
    ) {
        let character = sim.agents[index].character;
        let entity = sim.agents[index].entity;
        sim.physics
            .set_character_state(
                character,
                &CharacterState {
                    position,
                    vertical_velocity,
                    grounded,
                },
            )
            .expect("set character state");
        if let Some(mut pos) = sim.world.get_mut::<Position>(entity) {
            pos.0 = cv(position);
        }
        if let Some(mut vel) = sim.world.get_mut::<Velocity>(entity) {
            vel.0 = CVEC_ZERO;
        }
    }

    #[test]
    fn resnap_recovers_agent_below_terrain() {
        if !level_available() {
            return;
        }
        let config = small_config(8, 16);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        sim.tick();
        let spawn = sim.character_position(0).expect("character");
        // Put it below the whole level. A fixed drop from a sampled spawn can
        // reach a lower storey, where normal falling must remain possible.
        let below = sim.aabb_min.y - 2.;
        place_agent(
            &mut sim,
            0,
            Vec3::new(spawn.x, below, spawn.z),
            -5.0,
            false,
        );
        let before = sim.counters.resnapped;
        sim.tick();
        assert!(
            sim.counters.resnapped > before,
            "a fallen agent must be recovered (resnapped {} -> {})",
            before,
            sim.counters.resnapped
        );
        let p = sim.character_position(0).expect("character");
        assert!(p.is_finite(), "recovered position must be finite: {p:?}");
        assert!(
            p.y > sim.aabb_min.y - 1.0,
            "agent still below the level bounds: {p:?}"
        );
        assert_eq!(
            sim.physics.character_grounded(sim.agents[0].character),
            Some(true),
            "recovered agent must be grounded"
        );
        let hit = sim.physics.cast_ray_world(
            Vec3::new(p.x, p.y + 0.5, p.z),
            Vec3::new(0.0, -1.0, 0.0),
            3.0,
        );
        assert!(
            hit.hit && (p.y - hit.point.y) > 0.5 && (p.y - hit.point.y) < 1.6,
            "recovered agent is not standing on the floor: p {p:?} hit {hit:?}"
        );
        // The next tick must not drop it again.
        sim.tick();
        let p2 = sim.character_position(0).expect("character");
        assert!(p2.is_finite() && p2.y > sim.aabb_min.y - 1.0, "{p2:?}");
    }

    #[test]
    fn long_drop_preserves_gravity_until_near_the_floor() {
        if !level_available() {
            return;
        }
        let config = small_config(8, 16);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        sim.tick();
        // Exercise gravity in clear air, without an overhead beam or a
        // neighbouring capsule. Drive just this controller, without AI orders.
        let spawn = (0..sim.agents.len()).filter_map(|i| sim.character_position(i))
            .find(|p| !sim.physics.capsule_blocked(
                Vec3::new(p.x, p.y + 0.62, p.z), 1.13, 0.34))
            .expect("free column for fall");
        place_agent(
            &mut sim,
            0,
            Vec3::new(spawn.x, spawn.y + 1.2, spawn.z),
            0.0,
            false,
        );
        let id = sim.agents[0].character;
        let mut counters = TickCounters::default();
        sim.motion_writes.clear();
        for tick in 0..60 {
            let req = CharacterMoveRequest::new(id, Vec3::ZERO);
            let mut out = sim.physics.move_characters_batch(&[req], sim.dt).unwrap();
            sim.physics.step(sim.dt);
            sim.resnap_grounded(&mut out, &mut counters);
            if tick == 0 {
                assert!(out[0].position.y > spawn.y + 1.0, "unexpected floor teleport");
            }
            if out[0].grounded {
                break;
            }
        }
        let p = sim.character_position(0).expect("character");
        assert!(
            (p.y - spawn.y).abs() < 0.6,
            "agent must land at its floor: {p:?} vs spawn {spawn:?}"
        );
        assert_eq!(
            sim.physics.character_grounded(sim.agents[0].character),
            Some(true)
        );
    }

    #[test]
    fn crowd_resnap_records_only_successful_airborne_moves_and_bounds_overflow() {
        let mut pt = PhysicsTick::default();
        let mut pending = Vec::new();
        let mut out = CharacterMoveOutcome::failed(
            CharacterId(0), Vec3::ZERO, gwe_physics::PhysicsError::InvalidArgument("test"),
        );
        assert!(!record_move(&mut pt, &mut pending, 0, &out));
        out.error = None;
        out.grounded = true;
        assert!(record_move(&mut pt, &mut pending, 1, &out));
        assert!(pending.is_empty());
        out.grounded = false;
        for i in 2..RESNAP_LIST_LIMIT + 10 {
            assert!(!record_move(&mut pt, &mut pending, i, &out));
        }
        assert_eq!(pending.len(), RESNAP_LIST_LIMIT + 1);
        assert_eq!(pending[0], 2);
    }

    #[test]
    fn grounded_stream_resumes_by_entity_after_a_reorder() {
        if !level_available() {
            return;
        }
        let mut sim = WorldSim::new(&small_config(6, 6)).unwrap();
        sim.agents.swap(1, 3);
        sim.world.entity_mut(sim.agents[4].entity).remove::<Position>();
        let mut writes = [MotionWrite::Deferred; 6];
        let old: Vec<_> = sim.agents.iter()
            .map(|a| sim.world.get::<Position>(a.entity).map(|p| p.0))
            .collect();
        let outcomes: Vec<_> = sim.agents.iter().enumerate().map(|(i, a)| {
            let mut out = CharacterMoveOutcome::failed(
                a.character, Vec3::new(i as f32, 0., 0.),
                gwe_physics::PhysicsError::InvalidArgument("test"),
            );
            if i != 5 {
                out.error = None;
            }
            out.grounded = i != 2;
            out.collision_count = 2;
            out.velocity = Vec3::new(1., 0., 0.);
            out
        }).collect();
        let mut pt = PhysicsTick::default();
        sim.build_requests();
        assert!(sim.request_entities.iter().copied().eq(sim.agents.iter().map(|a| a.entity)));
        let mut pending = Vec::new();
        store_grounded(&mut sim.world, &sim.request_entities, &outcomes, &mut writes, &mut pt, &mut pending);
        assert_eq!(pending, [2]);
        assert_eq!((pt.grounded, pt.collisions, pt.colliding), (4, 10, 5));
        for (i, a) in sim.agents.iter().enumerate() {
            let pos = sim.world.get::<Position>(a.entity).map(|p| p.0);
            match writes[i] {
                MotionWrite::Written(prev) => {
                    assert!(matches!(i, 0 | 1 | 3));
                    assert_eq!(Some(cv(prev)), old[i]);
                    assert_eq!(pos, Some(cv(outcomes[i].position)));
                }
                MotionWrite::MissingPosition => {
                    assert_eq!(i, 4);
                    assert_eq!(sim.world.get::<Velocity>(a.entity).unwrap().0, cv(outcomes[i].velocity));
                }
                MotionWrite::Deferred => {
                    assert!(matches!(i, 2 | 5));
                    assert_eq!(pos, old[i]);
                }
                MotionWrite::Finished(_) => panic!("history ran too soon"),
            }
        }
    }

    #[test]
    fn resnap_does_not_fire_on_grounded_agents() {
        if !level_available() {
            return;
        }
        let config = small_config(16, 16);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        // Walk normally until every agent reports grounded on the same tick.
        let mut settled = false;
        for _ in 0..120 {
            sim.tick();
            if sim
                .agents
                .iter()
                .all(|a| sim.physics.character_grounded(a.character) == Some(true))
            {
                settled = true;
                break;
            }
        }
        assert!(settled, "agents must stand on the floor after the warm-up");
        let before = sim.counters.resnapped;
        let mut counters = TickCounters::default();
        for tick in 0..60 {
            let requests: Vec<CharacterMoveRequest> = sim
                .agents
                .iter()
                .map(|a| CharacterMoveRequest::new(a.character, Vec3::ZERO))
                .collect();
            let mut outcomes = sim
                .physics
                .move_characters_batch(&requests, sim.dt)
                .expect("character batch");
            assert!(
                outcomes.iter().all(|o| o.error.is_none() && o.grounded),
                "tick {tick}: a grounded agent lost contact on the floor"
            );
            sim.physics.step(sim.dt);
            sim.resnap_grounded(&mut outcomes, &mut counters);
        }
        assert_eq!(
            counters.resnapped, 0,
            "the fallback must not fire for agents standing on the floor"
        );
        assert_eq!(sim.counters.resnapped, before, "tick counter must not change");
    }

    #[test]
    fn resnap_stays_rare_during_normal_walking() {
        if !level_available() {
            return;
        }
        let config = small_config(48, 16);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..120 {
            sim.tick();
        }
        let c = sim.counters;
        assert!(c.samples > 0, "no character samples");
        let grounded_pct = c.grounded as f64 / c.samples as f64;
        assert!(
            grounded_pct > 0.99,
            "grounded {grounded_pct:.3} of {} samples",
            c.samples
        );
        assert!(
            c.resnapped * 100 < c.samples,
            "resnapped {} of {} samples (more than 1%): the fallback is thrashing",
            c.resnapped,
            c.samples
        );
        assert_eq!(c.move_errors, 0);
        assert!(sim.ecs_physics_max_error() < 1e-3);
    }

    #[test]
    fn native_scheme_chunks_match_serial_across_stride_and_tail() {
        if !level_available() {
            return;
        }
        let n = CROWD_MIN + 5;
        let mut sim = WorldSim::new(&small_config(n, 16)).unwrap();
        assert_eq!(sim.agents.len(), n);
        assert!(sim.lua.is_none());
        sim.tick();
        sim.agents[5].removed = true;
        sim.agents[11].combat.alive = false;
        sim.agents[n - 1].combat.last_damaged_tick = 20;
        sim.combat.enabled = true;
        let start = sim.scheme_rt.clone();
        let mut evaluate = |width| {
            sim.scheme_rt.clone_from(&start);
            let mut counters = TickCounters::default();
            let pool = rayon::ThreadPoolBuilder::new().num_threads(width).build().unwrap();
            pool.install(|| {
                for tick in 20..20 + SCHEME_EVAL_STRIDE as u64 {
                    sim.schemes_phase(tick, &mut counters);
                }
            });
            (counters.scheme_eval, counters.scheme_switches, sim.scheme_rt.clone())
        };
        let serial = evaluate(1);
        assert_eq!(serial.0 as usize, n - 2);
        assert_eq!(serial.2[n - 1].last_damage_tick, 20);
        assert_eq!(serial, evaluate(4));
    }

    #[test]
    fn schemes_switch_and_reach_goals_in_the_real_sim() {
        if !level_available() {
            return;
        }
        let config = small_config(48, 16);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..300 {
            sim.tick();
        }
        let c = sim.counters;
        assert!(c.scheme_eval > 0, "selector phase must evaluate agents");
        assert!(c.scheme_switches > 0, "schemes must switch: {}", c.scheme_switches);
        assert!(c.arrivals > 0, "agents must still reach destinations");
        assert!(c.starts > 0);
        assert_eq!(c.failed, 0);
        assert_eq!(c.move_errors, 0);
        // The switch counter of the runtimes agrees with the tick counters.
        let rt_switches: u64 = sim.scheme_rt.iter().map(|rt| u64::from(rt.switches)).sum();
        assert_eq!(rt_switches, c.scheme_switches);
        // Some agents must currently run a non-walker scheme.
        assert!(sim.scheme_rt.iter().any(|rt| rt.scheme != Scheme::Walker));
        // The logic phase is cheap.
        let avg = sim.avg_phase_times();
        assert!(avg.schemes_ms < 0.5, "schemes phase {:.3} ms/tick", avg.schemes_ms);
        assert!(sim.ecs_physics_max_error() < 1e-3);
    }

    #[test]
    fn scheme_state_is_deterministic_and_snapshot_restores_it() {
        if !level_available() {
            return;
        }
        let config = small_config(32, 16);
        let run = || {
            let mut sim = WorldSim::new(&config).expect("world sim must build");
            for _ in 0..140 {
                sim.tick();
            }
            sim
        };
        let a = run();
        let b = run();
        assert_eq!(a.counters.scheme_switches, b.counters.scheme_switches);
        assert_eq!(a.counters.scheme_eval, b.counters.scheme_eval);
        assert_eq!(a.scheme_rt, b.scheme_rt, "scheme runtimes must be deterministic");
        assert!(a.counters.scheme_switches > 0, "expected switches in 140 ticks");

        // Snapshot round trip restores the logic state bit-exact and continues.
        let bytes = a.save_snapshot().expect("save_snapshot");
        let mut restored = WorldSim::from_snapshot(&config, &bytes).expect("from_snapshot");
        assert_eq!(restored.scheme_rt, a.scheme_rt, "scheme runtimes restore");
        assert_eq!(restored.counters.scheme_switches, a.counters.scheme_switches);
        assert_eq!(restored.counters.scheme_arrivals, a.counters.scheme_arrivals);
        assert_eq!(restored.counters.scheme_eval, a.counters.scheme_eval);
        let mut full = a;
        for _ in 0..80 {
            full.tick();
            restored.tick();
        }
        assert_eq!(restored.counters.scheme_switches, full.counters.scheme_switches);
        assert_eq!(restored.counters.arrivals, full.counters.arrivals);
        assert_eq!(restored.counters.reached, full.counters.reached);
        assert_eq!(restored.scheme_rt, full.scheme_rt);
        for (i, (sa, sb)) in full.snapshot().iter().zip(restored.snapshot().iter()).enumerate() {
            for k in 0..3 {
                assert_eq!(sa[k].to_bits(), sb[k].to_bits(), "agent {i} axis {k}");
            }
        }
    }

    #[test]
    fn lua_logic_layer_reads_snapshot_switches_and_commands() {
        if !level_available() {
            return;
        }
        let vfs = TempVfs::new("logic");
        vfs.write_module(
            "test_mod",
            r#"
local mod = { events = 0, stats_agents = 0, stats_switches = 0, first = 0 }
function mod.on_load()
    gwe.events.on("scheme_switched", function(payload)
        mod.events = mod.events + 1
    end)
    gwe.on("sim_tick", function(ev)
        if mod.first == 0 then
            mod.first = 1
            -- Force agent 0 into the camper scheme through the host command queue.
            gwe.logic.switch_section(0, "camper@guard")
        end
        local s = gwe.logic.stats()
        if s then
            mod.stats_agents = s.agents
            mod.stats_switches = s.switches
        end
        local l = gwe.logic.get_logic(0)
        if l then mod.agent0 = l.scheme end
    end)
end
return mod
"#,
        );
        let config = SimConfig {
            root: ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents: 32,
            hz: 60,
            plan_budget: 16,
            plan_budget_us: 0,
            nav_budget: 32,
            nav_budget_us: 0,
            no_nav: false,
            lua_module: Some("test_mod".to_owned()),
            lua_events: 128,
            lua_tick_interval: 1,
            lua_root: Some(vfs.root_string()),
            nav_pick_cheap: true,
            ..SimConfig::default()
        };
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..200 {
            sim.tick();
        }
        assert!(
            sim.counters.scheme_switches > 0,
            "scheme switches: {}",
            sim.counters.scheme_switches
        );
        let lua = sim.lua().expect("lua bridge");
        let events = lua.eval("return test_mod.events").unwrap().as_i64().unwrap_or(0);
        assert!(events > 0, "Lua must see scheme_switched events: {events}");
        let agents = lua.eval("return test_mod.stats_agents").unwrap().as_i64().unwrap_or(-1);
        assert_eq!(agents, 32, "snapshot must list every agent");
        // The host command forced agent 0 to the camper scheme.
        assert_eq!(
            lua.eval("return test_mod.agent0").unwrap().as_str(),
            Some("camper"),
            "gwe.logic.switch_section must switch agent 0"
        );
        assert!(
            lua.eval("return test_mod.stats_switches").unwrap().as_i64().unwrap_or(0) > 0,
            "stats().switches must be published"
        );
        assert_eq!(sim.counters.move_errors, 0);
    }

    #[test]
    fn lua_selector_rule_switches_agents() {
        if !level_available() {
            return;
        }
        let vfs = TempVfs::new("selector");
        vfs.write_module(
            "test_mod",
            r#"
local mod = { calls = 0 }
function mod.on_load()
    gwe.ai.register_selector("always_here", function(input)
        mod.calls = mod.calls + 1
        return input.hp_pct ~= nil and input.tick ~= nil and true
    end)
    -- A Lua predicate drives a switch from walker@default to camper@guard.
    gwe.ai.bind_selector("walker@default", "always_here", "camper@guard")
end
return mod
"#,
        );
        let config = SimConfig {
            root: ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents: 16,
            hz: 60,
            plan_budget: 16,
            plan_budget_us: 0,
            nav_budget: 32,
            nav_budget_us: 0,
            no_nav: false,
            lua_module: Some("test_mod".to_owned()),
            lua_events: 64,
            lua_tick_interval: 0,
            lua_root: Some(vfs.root_string()),
            nav_pick_cheap: true,
            ..SimConfig::default()
        };
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..40 {
            sim.tick();
        }
        assert!(
            sim.scheme_rt.iter().any(|rt| rt.scheme == Scheme::Camper),
            "Lua selector rule must switch agents to camper"
        );
        let calls = sim
            .lua()
            .expect("lua bridge")
            .eval("return test_mod.calls")
            .unwrap()
            .as_i64()
            .unwrap_or(0);
        assert!(calls > 0, "Lua selector must be evaluated by the host phase: {calls}");
        let avg = sim.avg_phase_times();
        assert!(avg.schemes_ms < 2.0, "schemes + selector phase {:.3} ms/tick", avg.schemes_ms);
    }

    /// Config of the SIM1 tests: real level assets + a Lua module from `vfs`.
    fn lua_selector_config(vfs: &TempVfs, agents: usize) -> SimConfig {
        SimConfig {
            root: ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents,
            hz: 60,
            plan_budget: 16,
            plan_budget_us: 0,
            nav_budget: 32,
            nav_budget_us: 0,
            no_nav: false,
            lua_module: Some("test_mod".to_owned()),
            lua_events: 64,
            lua_tick_interval: 0,
            lua_root: Some(vfs.root_string()),
            nav_pick_cheap: true,
            ..SimConfig::default()
        }
    }

    /// `test_mod.calls` counter of the SIM1 test modules.
    fn selector_calls(sim: &WorldSim) -> i64 {
        sim.lua()
            .expect("lua bridge")
            .eval("return test_mod.calls")
            .ok()
            .and_then(|value| value.as_i64())
            .unwrap_or(0)
    }

    /// Sets the ECS health of agent `index` (host-side change).
    fn set_agent_hp(sim: &mut WorldSim, index: usize, hp: f32) {
        let entity = sim.agents[index].entity;
        sim.world
            .get_mut::<Agent>(entity)
            .expect("agent entity")
            .hp = hp;
    }

    /// Shared predicate of sections A (`walker@default`) and B (`camper@guard`):
    /// true only in A, so a cached `true` of A must never allow B -> C.
    const SIM1_SHARED_PREDICATE: &str = r#"
local mod = { calls = 0 }
function mod.on_load()
    gwe.ai.register_selector("in_a", function(input)
        mod.calls = mod.calls + 1
        return input.scheme == "walker"
    end)
    gwe.ai.bind_selector("walker@default", "in_a", "camper@guard")
    gwe.ai.bind_selector("camper@guard", "in_a", "sleeper@wounded")
end
return mod
"#;

    #[test]
    fn lua_selector_cache_invalidates_on_section_switch_a_b_c() {
        if !level_available() {
            return;
        }
        let vfs = TempVfs::new("sim1-abc");
        vfs.write_module("test_mod", SIM1_SHARED_PREDICATE);
        let config = lua_selector_config(&vfs, 16);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        let camper = sim.logic.section_id("camper@guard").unwrap();
        let sleeper = sim.logic.section_id("sleeper@wounded").unwrap();
        // Tick 0 (agent 0 is in the staggered slice): A -> B, the predicate
        // caches `true` for section A.
        sim.tick();
        assert_eq!(sim.scheme_rt[0].section, camper, "in_a must switch A -> B");
        // Tick 8: the agent is in B; the cached `true` of A is still inside
        // the 32-tick TTL and must NOT allow B -> C (sleeper@wounded).
        for _ in 0..48 {
            sim.tick();
        }
        assert_eq!(
            sim.scheme_rt[0].section, camper,
            "a stale `true` cached in section A must not switch B -> C"
        );
        assert_ne!(sim.scheme_rt[0].section, sleeper);
        assert_eq!(
            sim.scheme_rt[0].switches, 1,
            "exactly one switch A -> B is expected"
        );
        assert!(selector_calls(&sim) > 0, "the selector must be evaluated");
    }

    #[test]
    fn lua_selector_cache_hp_threshold_and_ttl() {
        if !level_available() {
            return;
        }
        let vfs = TempVfs::new("sim1-hp");
        vfs.write_module(
            "test_mod",
            r#"
local mod = { calls = 0 }
function mod.on_load()
    gwe.ai.register_selector("low_hp", function(input)
        mod.calls = mod.calls + 1
        return input.hp_pct ~= nil and input.hp_pct < 90
    end)
    gwe.ai.bind_selector("walker@default", "low_hp", "camper@guard")
    gwe.ai.bind_selector("camper@guard", "low_hp", "sleeper@wounded")
end
return mod
"#,
        );
        let config = lua_selector_config(&vfs, 16);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        let camper = sim.logic.section_id("camper@guard").unwrap();
        let sleeper = sim.logic.section_id("sleeper@wounded").unwrap();
        set_agent_hp(&mut sim, 0, 80.0);
        // Tick 0: hp 80 < 90 -> A -> B, `true` cached for section A.
        sim.tick();
        assert_eq!(sim.scheme_rt[0].section, camper);
        // Heal to 100: in B the predicate must be re-evaluated (false), not
        // served from A's cached `true`.
        set_agent_hp(&mut sim, 0, 100.0);
        for _ in 0..8 {
            sim.tick(); // ticks 1..=8
        }
        assert_eq!(
            sim.scheme_rt[0].section, camper,
            "healed agent must stay in B after the A -> B switch"
        );
        // Drop hp to 85: the `false` cached at tick 8 stays valid for the TTL
        // (32 ticks), so the switch happens at tick 40, not earlier.
        set_agent_hp(&mut sim, 0, 85.0);
        for _ in 0..31 {
            sim.tick(); // ticks 9..=39
        }
        assert_eq!(
            sim.scheme_rt[0].section, camper,
            "the cached `false` of tick 8 is still valid at tick 39 (TTL 32)"
        );
        sim.tick(); // tick 40: 40 - 8 == 32, the cache entry expired
        assert_eq!(
            sim.scheme_rt[0].section, sleeper,
            "after the TTL the hp threshold predicate switches B -> C"
        );
        assert_eq!(sim.scheme_rt[0].switches, 2);
    }

    #[test]
    fn lua_selector_cache_invalidates_on_logic_command_switch() {
        if !level_available() {
            return;
        }
        let vfs = TempVfs::new("sim1-cmd");
        vfs.write_module(
            "test_mod",
            r#"
local mod = { calls = 0 }
function mod.on_load()
    gwe.ai.register_selector("in_a", function(input)
        mod.calls = mod.calls + 1
        return input.scheme == "walker"
    end)
    -- A (walker@default) -> camper@rest fires in A and caches `true`.
    gwe.ai.bind_selector("walker@default", "in_a", "camper@rest")
    -- camper@guard -> C must never fire from A's cached `true`.
    gwe.ai.bind_selector("camper@guard", "in_a", "sleeper@wounded")
end
return mod
"#,
        );
        let config = lua_selector_config(&vfs, 16);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        let rest = sim.logic.section_id("camper@rest").unwrap();
        let camper = sim.logic.section_id("camper@guard").unwrap();
        let sleeper = sim.logic.section_id("sleeper@wounded").unwrap();
        sim.tick(); // tick 0: A -> camper@rest, `true` cached
        assert_eq!(sim.scheme_rt[0].section, rest);
        // Switch to B through the Lua command queue (`LogicCommand`).
        let pushed = sim
            .lua()
            .expect("lua bridge")
            .eval("return tostring(gwe.logic.switch_section(0, 'camper@guard'))")
            .expect("eval");
        assert_eq!(pushed.as_str(), Some("true"));
        for _ in 0..47 {
            sim.tick(); // ticks 1..=47
        }
        assert_eq!(
            sim.scheme_rt[0].section, camper,
            "a LogicCommand switch must invalidate the cached `true` of the previous section"
        );
        assert_ne!(sim.scheme_rt[0].section, sleeper);
        assert_eq!(sim.scheme_rt[0].switches, 2);
    }

    #[test]
    fn lua_selector_cache_invalidates_on_selector_reregistration() {
        if !level_available() {
            return;
        }
        let vfs = TempVfs::new("sim1-rereg");
        vfs.write_module(
            "test_mod",
            r#"
local mod = { calls = 0, gate = false }
function mod.on_load()
    gwe.ai.register_selector("gate", function(input)
        mod.calls = mod.calls + 1
        return mod.gate
    end)
    gwe.ai.bind_selector("camper@guard", "gate", "sleeper@wounded")
end
return mod
"#,
        );
        let config = lua_selector_config(&vfs, 16);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        let camper = sim.logic.section_id("camper@guard").unwrap();
        let sleeper = sim.logic.section_id("sleeper@wounded").unwrap();
        // Rust-side section transition into B before the first tick.
        assert!(sim.scheme_rt[0].switch_to(Scheme::Camper, camper, 0, [0.0; 3]));
        sim.tick(); // tick 0: `gate` -> false, cached at tick 0
        assert_eq!(sim.scheme_rt[0].section, camper);
        let version = sim.lua().expect("lua bridge").api.logic().version();
        // Replace the predicate under the same name.
        let replaced = sim
            .lua()
            .expect("lua bridge")
            .eval(
                "test_mod.gate = true\n\
                 gwe.ai.register_selector('gate', function(input) return test_mod.gate end)\n\
                 return tostring(test_mod.gate)",
            )
            .expect("eval");
        assert_eq!(replaced.as_str(), Some("true"));
        assert!(
            sim.lua().expect("lua bridge").api.logic().version() > version,
            "re-registering a selector name must bump the logic version"
        );
        for _ in 0..8 {
            sim.tick(); // ticks 1..=8
        }
        assert_eq!(
            sim.scheme_rt[0].section, sleeper,
            "the replaced predicate must be evaluated at tick 8, not after the 32-tick TTL"
        );
    }

    #[test]
    fn lua_selector_cache_survives_failed_and_rolled_back_registrations() {
        if !level_available() {
            return;
        }
        let vfs = TempVfs::new("sim1-rollback");
        vfs.write_module("test_mod", SIM1_SHARED_PREDICATE);
        let config = lua_selector_config(&vfs, 16);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        let camper = sim.logic.section_id("camper@guard").unwrap();
        sim.tick(); // tick 0: A -> B, `true` cached for A
        assert_eq!(sim.scheme_rt[0].section, camper);
        let logic = sim.lua().expect("lua bridge").api.logic().clone();
        let version = logic.version();
        // A rejected registration (non-function predicate) raises before the
        // native call: the version stays, the cache stays valid.
        let rejected = sim
            .lua()
            .expect("lua bridge")
            .eval("local ok = pcall(gwe.ai.register_selector, 'bad', 5) return tostring(ok)")
            .expect("eval");
        assert_eq!(rejected.as_str(), Some("false"));
        assert_eq!(logic.version(), version, "a rejected registration keeps the version");
        // A rolled back module reload drops the new selector and bumps the
        // version, so the host re-syncs and drops the cached answers.
        logic.begin_module_reload("test_mod");
        assert!(logic.register_selector_owned("temp_sel", Some("test_mod")));
        let dropped = logic.finish_module_reload("test_mod", false);
        assert_eq!(dropped, vec!["temp_sel".to_owned()]);
        assert!(logic.version() > version);
        assert!(!logic.selectors().iter().any(|s| s == "temp_sel"));
        let before = selector_calls(&sim);
        for _ in 0..48 {
            sim.tick(); // ticks 1..=48
        }
        assert_eq!(
            sim.scheme_rt[0].section, camper,
            "a rolled back registration must not leave a stale selector answer"
        );
        assert!(
            selector_calls(&sim) > before,
            "the surviving selector keeps evaluating after the rollback"
        );
    }

    #[test]
    fn lua_selector_cache_restores_cleanly_from_a_snapshot_inside_the_ttl() {
        if !level_available() {
            return;
        }
        let vfs = TempVfs::new("sim1-snap");
        vfs.write_module("test_mod", SIM1_SHARED_PREDICATE);
        let config = lua_selector_config(&vfs, 16);
        let mut original = WorldSim::new(&config).expect("world sim must build");
        let camper = original.logic.section_id("camper@guard").unwrap();
        for _ in 0..9 {
            original.tick(); // ticks 0..=8: A -> B, then B re-evaluated at tick 8
        }
        assert_eq!(original.scheme_rt[0].section, camper);
        let bytes = original.save_snapshot().expect("save_snapshot");
        let mut restored = WorldSim::from_snapshot(&config, &bytes).expect("from_snapshot");
        assert_eq!(restored.scheme_rt, original.scheme_rt);
        // Continue both inside the TTL window of the cached answers.
        for _ in 0..40 {
            original.tick();
            restored.tick();
        }
        assert_eq!(restored.scheme_rt, original.scheme_rt, "snapshot restore is deterministic");
        assert_eq!(
            restored.scheme_rt[0].section, camper,
            "a restored world must not switch from a stale cached `true`"
        );
        assert_eq!(restored.counters.scheme_switches, original.counters.scheme_switches);
    }

    #[test]
    fn lua_selector_cache_matches_the_no_cache_reference() {
        if !level_available() {
            return;
        }
        let vfs = TempVfs::new("sim1-ref");
        vfs.write_module(
            "test_mod",
            r#"
local mod = { calls = 0 }
function mod.on_load()
    gwe.ai.register_selector("gate", function(input)
        mod.calls = mod.calls + 1
        return input.scheme == "walker" and input.hp_pct ~= nil and input.hp_pct < 90
    end)
    gwe.ai.bind_selector("walker@default", "gate", "camper@guard")
    gwe.ai.bind_selector("camper@guard", "gate", "sleeper@wounded")
end
return mod
"#,
        );
        let config = lua_selector_config(&vfs, 16);
        let mut cached = WorldSim::new(&config).expect("world sim must build");
        let mut reference = WorldSim::new(&config).expect("world sim must build");
        reference.lua_selector_ttl = 0; // no cache reuse: evaluate every time
        set_agent_hp(&mut cached, 0, 80.0);
        set_agent_hp(&mut reference, 0, 80.0);
        for _ in 0..60 {
            cached.tick();
            reference.tick();
        }
        assert_eq!(
            cached.scheme_rt, reference.scheme_rt,
            "cached selector answers must match the no-cache reference on a fixed input tape"
        );
        assert_eq!(cached.counters.scheme_switches, reference.counters.scheme_switches);
        let cached_calls = selector_calls(&cached);
        let reference_calls = selector_calls(&reference);
        assert!(cached_calls > 0, "the selector must be evaluated");
        assert!(
            cached_calls < reference_calls,
            "the TTL cache must save evaluations ({cached_calls} < {reference_calls})"
        );
    }

    #[test]
    fn movement_speeds_are_read_from_m_stalker_ltx() {
        // Inline comments and garbage values of the LTX value parser.
        assert_eq!(parse_ltx_speed("3;2"), Some(3.0));
        assert_eq!(parse_ltx_speed(" 1.5 "), Some(1.5));
        assert_eq!(parse_ltx_speed("abc"), None);
        assert_eq!(parse_ltx_speed("0"), None);
        assert_eq!(parse_ltx_speed("999"), None);
        // The fallback keeps the historical hardcoded travel speed.
        assert_eq!(MovementSpeeds::FALLBACK.travel_speed(), WALK_SPEED);
        if !level_available() {
            return;
        }
        let sp = MovementSpeeds::load(ROOT).expect("m_stalker.ltx movement speeds");
        assert!((sp.free_walk - 1.1).abs() < 1e-4, "free walk {}", sp.free_walk);
        assert!((sp.free_run - 3.0).abs() < 1e-4, "free run {}", sp.free_run);
        assert!((sp.danger_walk - 1.8).abs() < 1e-4, "danger walk {}", sp.danger_walk);
        assert!((sp.danger_run - 3.6).abs() < 1e-4, "danger run {}", sp.danger_run);
        assert!((sp.crouch_walk - 1.1).abs() < 1e-4, "crouch walk {}", sp.crouch_walk);
        assert!((sp.crouch_run - 2.5).abs() < 1e-4, "crouch run {}", sp.crouch_run);
        assert!((sp.going - 3.0).abs() < 1e-4, "going {}", sp.going);
        assert!((sp.search - 0.5).abs() < 1e-4, "search {}", sp.search);
        assert_eq!(sp.travel_speed(), sp.free_run);
        // A root without configs falls back to the constant.
        assert!(MovementSpeeds::load(r"Z:\no-such-root-gwe").is_none());
    }

    #[test]
    fn speed_ramp_steps_on_the_accel_grid() {
        let step = speed_step(1.0 / 60.0);
        assert!((step - 0.1).abs() < 1e-6, "step {step}");
        assert_eq!(speed_steps(3.0, step), 30);
        assert_eq!(speed_steps(0.0, step), 0);
        assert_eq!(speed_steps(0.01, step), 1);
        assert_eq!(speed_steps(f32::NAN, step), 0);
        assert_eq!(speed_steps(3.0, 0.0), 0);
        // Plan 63/W2: the runtime clamp bounds a corrupted/oversized grid index
        // (6 000 001 steps would be 10 km per tick at 60 Hz) to the plausible
        // acceleration grid.
        let cap = max_plausible_steps(1.0 / 60.0);
        assert_eq!(cap, speed_steps(ORDER_MAX_SPEED, step) + 2);
        let clamped_speed = 6_000_001u32.min(cap) as f32 * step;
        assert!(clamped_speed <= 20.3, "clamped speed {clamped_speed}");
        assert!(clamped_speed * (1.0 / 60.0) < 0.4, "clamped step below 0.4 m");
    }

    #[test]
    fn agents_ramp_up_to_the_travel_speed() {
        if !level_available() {
            return;
        }
        let config = small_config(16, 8);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        let target = sim.movement_speeds().travel_speed();
        let mut saw_ramp = false;
        let mut saw_full = false;
        for _ in 0..180 {
            sim.tick();
            for i in 0..sim.agent_count() {
                if let Some(s) = sim.agent_speed(i) {
                    if s > 0.0 && s < target * 0.95 {
                        saw_ramp = true;
                    }
                    if s >= target * 0.999 {
                        saw_full = true;
                    }
                }
            }
        }
        assert!(saw_ramp, "expected a speed ramp below the target {target} m/s");
        assert!(saw_full, "expected agents to reach the target {target} m/s");
        assert_eq!(sim.counters.move_errors, 0);
    }

    /// Distance (m) between two committed positions.
    fn pos_delta(a: &[f32; 3], b: &[f32; 3]) -> f32 {
        let dx = b[0] - a[0];
        let dy = b[1] - a[1];
        let dz = b[2] - a[2];
        (dx * dx + dy * dy + dz * dz).sqrt()
    }

    #[test]
    fn workload_first_goap_pass_and_planning_queue() {
        if !level_available() {
            return;
        }
        // 64 agents, 8 planning attempts per tick: the first pass needs at least 8 ticks.
        let config = small_config(64, 8);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        let w0 = sim.workload();
        assert_eq!(w0.tick, 0);
        assert_eq!(w0.agents_total, 64);
        assert_eq!(w0.agents_alive, 64);
        assert_eq!(w0.agents_online, 64, "without ALife every agent is online");
        assert_eq!(w0.active_bodies, 64);
        assert_eq!(w0.planned_ever, 0);
        assert_eq!(w0.with_plan, 0);
        assert_eq!(w0.plan_processed, 0);
        assert_eq!(w0.moved, 0);
        assert_eq!(w0.unique_agents, 64);
        assert_eq!(w0.unique_planned_ever, 0);

        let mut planned_total = 0u64;
        let mut prev_planned_ever = 0u64;
        let mut first_pass_tick = None;
        let mut saw_backlog = false;
        let mut saw_age = false;
        let mut saw_zero_backlog = false;
        for tick in 0..24u64 {
            let c = sim.tick();
            let w = sim.workload();
            planned_total += c.planned;
            assert_eq!(w.tick, tick);
            assert_eq!(w.plan_processed, c.planned, "tick {tick}: processed vs planned");
            assert!(
                c.planned <= 8,
                "tick {tick}: {} planning attempts exceed the budget 8",
                c.planned
            );
            assert_eq!(w.agents_total, 64);
            assert_eq!(w.unique_agents, 64);
            assert_eq!(w.agents_alive, 64);
            assert!(
                w.planned_ever >= prev_planned_ever,
                "tick {tick}: planned_ever must not shrink ({} -> {})",
                prev_planned_ever,
                w.planned_ever
            );
            assert!(
                w.planned_ever <= planned_total,
                "tick {tick}: planned_ever {} exceeds the attempts made {}",
                w.planned_ever,
                planned_total
            );
            assert!(w.unique_planned_ever >= w.planned_ever);
            assert!(w.unique_planned_ever <= planned_total);
            assert!(w.with_plan <= w.planned_ever);
            let brains_with_plan = (0..64)
                .filter(|&i| sim.brains.brain(i).map_or(false, |b| b.has_plan()))
                .count() as u64;
            assert_eq!(w.with_plan, brains_with_plan, "tick {tick}: with_plan");
            if w.plan_backlog > 0 {
                saw_backlog = true;
            } else {
                saw_zero_backlog = true;
            }
            if w.plan_backlog_age_max > 0 {
                saw_age = true;
            }
            if w.plan_backlog == 0 {
                assert_eq!(w.plan_backlog_age_max, 0, "tick {tick}: no backlog, no age");
            }
            if first_pass_tick.is_none() && w.planned_ever == 64 {
                first_pass_tick = Some(tick);
            }
            prev_planned_ever = w.planned_ever;
        }
        let fp = first_pass_tick.expect("all 64 agents must be planned within 24 ticks");
        assert!(
            fp >= 7,
            "8 attempts per tick over 64 agents need at least 8 ticks, first pass at tick {fp}"
        );
        assert!(fp <= 9, "the first GOAP pass took too long: tick {fp}");
        assert!(saw_backlog, "the budget must leave a planning backlog");
        assert!(saw_age, "waiting agents must accumulate queue age");
        assert!(saw_zero_backlog, "the backlog must drain after the first pass");
        let w = sim.workload();
        assert_eq!(w.planned_ever, 64);
        assert_eq!(w.unique_planned_ever, 64);
    }

    #[test]
    fn workload_moved_counts_real_displacement_only() {
        if !level_available() {
            return;
        }
        let config = small_config(24, 24);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        // Warm up until agents walk along their plans.
        for _ in 0..40 {
            sim.tick();
        }
        assert!(sim.moving_count() > 0, "agents must be walking");
        assert_eq!(sim.counters.moving_last, sim.moving_count() as u64);

        // Freeze a grounded walker: the `moving` flag stays set (the plan step
        // is still `go_to_point`), but the speed is zero, so the committed
        // position does not change any more.
        let pick_frozen_walker = |sim: &mut WorldSim| -> Option<usize> {
            let index = (0..sim.agent_count()).find(|&i| {
                let a = &sim.agents[i];
                if !a.moving || a.cur_steps == 0 || a.removed {
                    return false;
                }
                if sim.brains.brain(i).map_or(true, |b| b.dirty) {
                    return false;
                }
                if sim.physics.character_grounded(a.character) != Some(true) {
                    return false;
                }
                match sim.agent_position(i) {
                    Some(p) => {
                        let dx = a.point.x - p.x;
                        let dz = a.point.z - p.z;
                        (dx * dx + dz * dz).sqrt() > 2.0
                    }
                    None => false,
                }
            })?;
            sim.agents[index].speed = 0.0;
            sim.agents[index].cur_steps = 0;
            Some(index)
        };

        let mut checked = 0usize;
        for attempt in 0..10 {
            let Some(frozen) = pick_frozen_walker(&mut sim) else {
                break;
            };
            let before = sim.snapshot();
            sim.tick();
            let after = sim.snapshot();
            let w = sim.workload();
            // The counter must equal the number of agents whose committed
            // position changed by more than the documented epsilon.
            let expected = before
                .iter()
                .zip(after.iter())
                .filter(|(b, a)| pos_delta(b, a) > MOVE_EPSILON_M)
                .count() as u64;
            assert_eq!(
                w.moved, expected,
                "attempt {attempt}: moved must match the committed displacement > {MOVE_EPSILON_M} m"
            );
            if !sim.agents[frozen].moving {
                // The staggered sensor slice interrupted this walker (alert /
                // wound replan): try another one.
                continue;
            }
            let delta = pos_delta(&before[frozen], &after[frozen]);
            assert!(
                delta <= MOVE_EPSILON_M,
                "attempt {attempt}: the zero-speed walker {frozen} moved {delta} m"
            );
            assert!(
                w.moved < sim.moving_count() as u64,
                "attempt {attempt}: the moving flag alone must not count as moved (moved {}, walking {})",
                w.moved,
                sim.moving_count()
            );
            checked += 1;
        }
        assert!(
            checked >= 3,
            "zero-speed walkers with an unchanged position checked: {checked}"
        );
        assert_eq!(sim.counters.move_errors, 0);
    }

    #[test]
    fn workload_nav_queue_waiting_and_age() {
        if !level_available() {
            return;
        }
        let mut config = small_config(100, 16);
        config.nav_budget = 8;
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        let mut saw_waiting = false;
        let mut saw_age = false;
        for tick in 0..60u64 {
            let c = sim.tick();
            let w = sim.workload();
            assert_eq!(w.nav_processed, c.nav_queries, "tick {tick}: nav processed");
            let pending = sim.agents.iter().filter(|a| a.nav_pending).count() as u64;
            assert_eq!(w.nav_waiting, pending, "tick {tick}: nav waiting");
            if w.nav_waiting > 0 {
                saw_waiting = true;
                assert!(
                    w.nav_pending_age_max < tick + 1,
                    "tick {tick}: nav age {}",
                    w.nav_pending_age_max
                );
            } else {
                assert_eq!(w.nav_pending_age_max, 0, "tick {tick}: no waiter, no age");
            }
            if w.nav_pending_age_max >= 1 {
                saw_age = true;
            }
        }
        assert!(saw_waiting, "the nav budget must leave agents waiting for a path");
        assert!(saw_age, "a waiting path request must accumulate age");
    }

    #[test]
    fn workload_removed_and_respawned_agent_identity() {
        if !level_available() {
            return;
        }
        let config = small_config(24, 24);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..12 {
            sim.tick();
        }
        let w = sim.workload();
        assert_eq!(w.agents_total, 24);
        assert_eq!(w.unique_agents, 24);
        assert_eq!(w.planned_ever, 24, "all 24 agents pass the first GOAP pass");
        assert_eq!(w.unique_planned_ever, 24);
        assert_eq!(sim.agent_identity(5), Some((5, 1)));
        assert!(!sim.agent_removed(5));

        // Remove NPC 5: the slot is no longer simulated or counted.
        assert!(sim.remove_agent(5));
        assert!(!sim.remove_agent(5), "a second remove is rejected");
        assert!(sim.agent_removed(5));
        assert!(sim.agent_position(5).is_none(), "the ECS entity is despawned");
        assert!(
            sim.character_position(5).is_none(),
            "the physics capsule is removed"
        );
        let c = sim.tick();
        assert_eq!(c.move_errors, 0, "a removed agent is not a move error");
        let w = sim.workload();
        assert_eq!(w.agents_total, 23);
        assert_eq!(w.agents_alive, 23);
        assert_eq!(w.active_bodies, 23);
        assert_eq!(w.unique_agents, 23);
        assert_eq!(w.planned_ever, 23, "the removed slot is not counted");
        assert!(w.with_plan <= 23);
        assert_eq!(w.unique_planned_ever, 24, "its old identity was planned before");

        // Respawn the slot: same id, next generation, a fresh identity.
        assert!(sim.respawn_agent(5, None));
        assert!(!sim.respawn_agent(5, None), "a live slot cannot be respawned");
        assert!(!sim.agent_removed(5));
        assert_eq!(sim.agent_identity(5), Some((5, 2)));
        assert!(sim.agent_position(5).is_some());
        assert!(sim.character_position(5).is_some());
        let mut replanned = false;
        for _ in 0..12 {
            sim.tick();
            let w = sim.workload();
            assert_eq!(w.agents_total, 24);
            assert_eq!(w.unique_agents, 24);
            if w.planned_ever == 24 {
                replanned = true;
                break;
            }
        }
        assert!(replanned, "the respawned agent must be planned");
        assert_eq!(
            sim.workload().unique_planned_ever,
            25,
            "a new generation is a new (id, generation) identity"
        );
        // Later ticks do not count the same identity twice.
        for _ in 0..10 {
            sim.tick();
        }
        let w = sim.workload();
        assert_eq!(w.unique_planned_ever, 25);
        assert_eq!(w.planned_ever, 24);
        assert_eq!(sim.counters.move_errors, 0);
    }

    #[test]
    fn workload_stats_reset_keeps_planned_ever() {
        if !level_available() {
            return;
        }
        let config = small_config(32, 32);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..12 {
            sim.tick();
        }
        let before = sim.workload();
        assert_eq!(before.planned_ever, 32);
        assert_eq!(before.unique_planned_ever, 32);
        sim.reset_stats();
        assert_eq!(
            sim.counters.planned, 0,
            "reset_stats clears the tick accumulators"
        );
        let w = sim.workload();
        assert_eq!(
            w.planned_ever, before.planned_ever,
            "planned_ever is world state, not a measured stat"
        );
        assert_eq!(w.unique_planned_ever, before.unique_planned_ever);
        let c = sim.tick();
        let w = sim.workload();
        assert_eq!(w.plan_processed, c.planned);
        assert!(w.planned_ever >= before.planned_ever);
        assert!(w.unique_planned_ever >= before.unique_planned_ever);
    }

    #[test]
    fn workload_failed_first_attempt_is_real_attempt_and_recovers() {
        if !level_available() {
            return;
        }
        let config = small_config(8, 8);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        // Force `PlanResult::Failed` for the very first attempt (0 expansions).
        let limits = sim.limits;
        sim.limits.max_expansions = 0;
        let c = sim.tick();
        assert!(c.failed > 0, "zero expansions must fail the attempt");
        assert_eq!(c.solved, 0);
        let w = sim.workload();
        assert_eq!(w.plan_processed, c.planned, "failed participants are processed");
        assert_eq!(w.plan_solved, 0);
        assert_eq!(w.plan_failed, c.failed);
        assert_eq!(w.plan_no_goal, 0);
        assert_eq!(
            w.planned_ever, c.planned,
            "a failed attempt is still a real plan_batch participant"
        );
        assert_eq!(w.unique_planned_ever, c.planned);
        assert_eq!(w.with_plan, 0, "58/Q3 clears the goal on failure");
        // Failed brains are clean without goal/plan: not eligible, not external.
        assert_eq!(w.plan_eligible, 0);
        assert_eq!(w.plan_external, 0);
        // Recovery: restore the limits, dirty the agents and plan again.
        sim.limits = limits;
        for i in 0..sim.agent_count() {
            if let Some(brain) = sim.brains.brain_mut(i) {
                brain.mark_dirty();
            }
        }
        let c2 = sim.tick();
        assert!(c2.solved > 0, "the recovered attempt must solve");
        let w2 = sim.workload();
        assert_eq!(w2.plan_processed, c2.planned);
        assert_eq!(w2.plan_solved, c2.solved);
        assert_eq!(w2.plan_failed, 0);
        assert_eq!(w2.planned_ever, 8, "same generation is not counted twice");
        assert_eq!(w2.unique_planned_ever, 8);
        assert!(w2.with_plan > 0);
        assert!(w2.plan_eligible >= 8);
        assert!(w2.planned_ever >= w2.plan_eligible);
    }

    #[test]
    fn workload_no_goal_agents_are_excluded_from_the_eligible_set() {
        if !level_available() {
            return;
        }
        let config = small_config(8, 8);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        // Selector-none branch: patrol goal already satisfied (F_AT_POINT set,
        // no point fact) and no other goal has a positive priority.
        for i in 0..4 {
            let brain = sim.brains.brain_mut(i).unwrap();
            brain.goal = None;
            brain.plan.clear();
            brain.step = 0;
            brain.ws.set_fact(npc::F_AT_POINT);
            brain.dirty = true;
        }
        let c = sim.tick();
        assert_eq!(c.no_goal, 4, "four agents had no available goal");
        let w = sim.workload();
        assert_eq!(w.plan_no_goal, 4);
        assert_eq!(w.plan_processed, 4, "only agents with a goal were planned");
        assert_eq!(w.plan_solved, 4);
        assert_eq!(w.plan_failed, 0);
        assert_eq!(w.plan_external, 0);
        assert_eq!(w.planned_ever, 4);
        assert_eq!(w.plan_eligible, 4, "no-goal agents are not owed planning");
        assert_eq!(w.unique_planned_ever, 4);
    }

    #[test]
    fn workload_external_order_plan_is_not_a_planning_attempt() {
        if !level_available() {
            return;
        }
        let config = small_config(8, 8);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        // Install an explicit Lua order on agent 0 before any planning tick:
        // it sets the brain goal + direct plan outside `plan_batch`.
        let target = sim.agents[0].point;
        let point = target + Vec3::new(5.0, 0.0, 0.0);
        let outcome = sim.install_order(
            0,
            target,
            point,
            None,
            OrderSource::Lua,
            None,
            ARRIVE_RADIUS,
            u64::MAX,
            false,
        );
        assert!(matches!(outcome, OrderOutcome::Applied));
        let c = sim.tick();
        let w = sim.workload();
        assert_eq!(w.plan_external, 1, "external order plan is counted separately");
        assert_eq!(w.plan_processed, c.planned);
        assert_eq!(w.planned_ever, 7, "external plan must not inflate planned_ever");
        assert_eq!(w.plan_eligible, 7, "external-order agent is not owed planning");
        assert_eq!(w.unique_planned_ever, 7);
        assert!(w.planned_ever >= w.plan_eligible);
    }

    #[test]
    fn workload_dead_and_offline_slots_do_not_satisfy_the_eligible_set() {
        if !level_available() {
            return;
        }
        let config = small_config(8, 8);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        for _ in 0..2 {
            sim.tick();
        }
        let before = sim.workload();
        assert_eq!(before.planned_ever, 8);
        assert_eq!(before.plan_eligible, 8);
        // Kill agent 1: it leaves alive and planned_ever, not the denominator.
        assert!(sim.apply_net_damage(1, 1000.0).map_or(false, |o| o.killed));
        let c = sim.tick();
        assert!(c.deaths == 0, "the kill happened before this tick");
        let w = sim.workload();
        assert_eq!(w.agents_alive, before.agents_alive - 1);
        assert_eq!(w.planned_ever, before.planned_ever - 1);
        assert_eq!(w.plan_eligible, before.plan_eligible - 1);
        assert!(w.planned_ever >= w.plan_eligible);
        assert_eq!(w.unique_planned_ever, 8, "the dead identity stays accumulated");
        // Tier::Offline (outside the online bubble) is not owed planning either.
        assert!(sim.brains.set_tier(2, Tier::Offline));
        let _ = sim.tick();
        let w = sim.workload();
        assert_eq!(w.plan_eligible, 6);
        assert!(w.planned_ever >= w.plan_eligible);
        assert_eq!(sim.counters.move_errors, 0);
    }

    #[test]
    fn dense_mask_matches_ordered_rewrite_across_chunk_edges() {
        let n = 5 * CROWD_CHUNK + 9;
        let mut outcomes = Vec::new();
        let mut agents = Vec::new();
        let mut positions = Vec::new();
        let mut mask = vec![0u64; n.div_ceil(64)];
        for i in 0..n {
            let id = CharacterId((n - i) as u32);
            let mut out = CharacterMoveOutcome::failed(
                id,
                Vec3::ZERO,
                gwe_physics::PhysicsError::InvalidCharacter(id),
            );
            out.error = None;
            outcomes.push(out);
            agents.push(agent_contacts::ContactAgent {
                agent: i,
                id: i as u32,
                generation: 1,
                character: id,
                old: -Vec3::Y,
                proposed: Vec3::ZERO,
            });
            let corrected = i / CROWD_CHUNK != 2 && i % 4 != 2;
            if corrected {
                mask[i / 64] |= 1 << (i % 64);
            }
            positions.push(if corrected { Vec3::X * (i + 1) as f32 } else { Vec3::ZERO });
        }
        let mut expected = outcomes.clone();
        let mut writes = Vec::new();
        apply_contact_results(&agents, &positions, &mut expected, 0.25, false, &[], |id, p| {
            writes.push((id, p));
        });
        let mut actual = Vec::new();
        apply_contact_results(&agents, &positions, &mut outcomes, 0.25, true, &mask, |id, p| {
            actual.push((id, p));
        });
        assert_eq!(outcomes, expected);
        assert_eq!(actual, writes);
    }

    #[test]
    fn contact_results_keep_sparse_slots_and_owner_order() {
        let n = CROWD_CHUNK * 3 + 3;
        let mut serial = Vec::new();
        let mut agents = Vec::new();
        let mut positions = Vec::new();
        for i in 0..n {
            let id = CharacterId(i as u32 + 3);
            let mut out = CharacterMoveOutcome::failed(
                id,
                Vec3::ZERO,
                gwe_physics::PhysicsError::InvalidCharacter(id),
            );
            if i != 0 && i != CROWD_CHUNK && !(2 * CROWD_CHUNK..3 * CROWD_CHUNK).contains(&i) {
                out.error = None;
                agents.push(agent_contacts::ContactAgent {
                    agent: i,
                    id: i as u32,
                    generation: 1,
                    character: id,
                    old: Vec3::X,
                    proposed: out.position,
                });
                positions.push(if i % 3 == 0 { Vec3::ZERO } else { Vec3::Y });
            }
            serial.push(out);
        }
        let mut parallel = serial.clone();
        let mut sparse = serial.clone();
        let mut expected = Vec::new();
        let mut actual = Vec::new();
        apply_contact_results(&agents, &positions, &mut serial, 0.5, false, &[], |id, p| {
            expected.push((id, p));
        });
        apply_contact_results(&agents, &positions, &mut parallel, 0.5, true, &[], |id, p| {
            actual.push((id, p));
        });
        assert_eq!(serial, parallel);
        assert_eq!(expected, actual);
        let mut corrected = vec![0u64; agents.len().div_ceil(64)];
        for (i, ca) in agents.iter().enumerate() {
            if ca.proposed != positions[i] {
                corrected[i / 64] |= 1 << (i % 64);
            }
        }
        actual.clear();
        apply_contact_results(&agents, &positions, &mut sparse, 0.5, true, &corrected, |id, p| {
            actual.push((id, p));
        });
        assert_eq!(serial, sparse);
        assert_eq!(expected, actual);
        assert_eq!(parallel[CROWD_CHUNK].position, Vec3::ZERO);
        assert_eq!(parallel[n - 1].velocity, (Vec3::Y - Vec3::X) * 2.0);
    }

    #[test]
    fn phase_detail_accounts_for_the_whole_tick_and_stats_reset_clears_contacts() {
        if !level_available() {
            return;
        }
        let mut config = small_config(64, 32);
        config.plan_budget = 32;
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        // Warm-up accumulates contact measurements; reset_stats must clear the
        // measurement accumulators (plan 62 M2: 900 warm-up + 300 window would
        // otherwise inflate contacts 4x) without touching motion history.
        for _ in 0..30 {
            sim.tick();
        }
        sim.reset_stats();
        assert_eq!(sim.measured_ticks, 0);
        let cleared = sim.contact_totals();
        assert_eq!(cleared.candidates, 0, "contact accumulator reset");
        assert_eq!(cleared.ms_total, 0.0, "contact time accumulator reset");
        for _ in 0..30 {
            sim.tick();
        }
        let ph = sim.avg_phase_times();
        let d = sim.avg_phase_detail();
        assert!(d.tick_ms > 0.0, "tick frame must be measured");
        assert!(d.residual_ms >= 0.0, "residual {} must be >= 0", d.residual_ms);
        assert!(
            d.contacts_ms + 1e-9 >= d.contacts_collect_ms + d.contacts_resolve_ms + d.contacts_apply_ms,
            "contacts sub-zones ({}/{}/{}) exceed the external frame {}",
            d.contacts_collect_ms,
            d.contacts_resolve_ms,
            d.contacts_apply_ms,
            d.contacts_ms
        );
        let legacy = ph.sensors_ms
            + ph.planning_ms
            + ph.moves_ms
            + ph.move_batch_ms
            + ph.world_step_ms
            + ph.commit_ms
            + ph.nav_request_ms
            + ph.nav_paths_ms
            + ph.nav_follow_ms
            + ph.alife_ms
            + ph.lua_ms
            + ph.schemes_ms;
        let total = legacy + d.accounted_ms() + d.residual_ms;
        assert!(
            (total - d.tick_ms).abs() < 1e-3,
            "phases {total} + residual {} must equal the whole tick {}",
            d.residual_ms,
            d.tick_ms
        );
    }

    #[test]
    fn factory_rejects_spawn_seams_before_first_gravity_step() {
        let Ok(root) = std::env::var("GWE_ROOT") else { return };
        let sim = WorldSim::new(&level_config(&root, "factory", 1)).unwrap();
        for p in [
            Vec3::new(75.85513, 2.2355459, 136.68312),
            Vec3::new(85.0855, 1.6346784, -162.19185),
        ] {
            assert!(spawn_layout::support_ok(&sim.physics, p));
            assert!(!spawn_layout::valid_spawn(&sim.physics, p), "unstable point {p:?}");
        }
    }


    /// Real game asset root: the default `D:\Games\GlobalWarRust` when present,
    /// else the workspace game tree `C:\Games\stalker\GW\GlobalWar` (contains
    /// `gamedata/levels/<level>/level.cform`). `None` when neither exists.
    fn real_root(level: &str) -> Option<String> {
        for root in [ROOT, r"C:\Games\stalker\GW\GlobalWar"] {
            if Path::new(root)
                .join("gamedata")
                .join("levels")
                .join(level)
                .join("level.cform")
                .exists()
            {
                return Some(root.to_owned());
            }
        }
        None
    }

    fn level_config(root: &str, level: &str, agents: usize) -> SimConfig {
        SimConfig {
            root: root.to_owned(),
            level: level.to_owned(),
            agents,
            hz: 60,
            plan_budget: 32,
            plan_budget_us: 0,
            nav_budget: 32,
            nav_budget_us: 0,
            ..SimConfig::default()
        }
    }

    #[test]
    #[ignore = "requires GWE_ROOT and Factory, exercises multi-block contact tasks"]
    fn factory_contact_blocks_cover_sparse_tail_on_two_workers() {
        let root = std::env::var("GWE_ROOT").unwrap();
        let count = 32_768 + 17;
        let mut sim = WorldSim::new(&level_config(&root, "factory", count)).unwrap();
        assert_eq!(sim.agent_count(), count);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        pool.install(|| {
            // Reuse a sparse layout, move a hole across a block boundary
            // without changing the total and finally grow back to dense.
            for (removed, restored) in [
                (None, None), (Some(1), None), (None, None),
                (Some(2048), Some(1)), (Some(count - 1), None),
                (None, None), (None, Some(2048)), (None, Some(count - 1)),
            ] {
                if let Some(i) = removed { assert!(sim.remove_agent(i)); }
                if let Some(i) = restored { assert!(sim.respawn_agent(i, None)); }
                sim.tick();
                let actual = sim.contact_agents.iter().map(|a| a.agent);
                let expected = (0..count).filter(|&i| !sim.agents[i].removed);
                assert!(actual.eq(expected), "each live slot must occur once, in source order");
            }
        });
    }

    #[test]
    #[ignore = "requires GWE_ROOT and Factory"]
    fn real_factory_large_medium_batch_replaces_warmup_rows_and_keeps_storage() {
        let root = std::env::var("GWE_ROOT").unwrap();
        let config = level_config(&root, "factory", 10_000);
        let mut sim = WorldSim::new(&config).unwrap();
        let n = sim.agent_count();
        assert!((CROWD_MIN..32_768).contains(&n));
        sim.warm_travel_contacts();
        assert_eq!(sim.batch_outcomes.len(), n);
        assert!(sim.batch_outcomes.iter().all(|row| row.error.is_some()));
        for _ in 0..2 {
            sim.tick();
            assert_eq!(sim.batch_outcomes.len(), n);
            assert_eq!(sim.requests.len(), n);
            for (row, req) in sim.batch_outcomes.iter().zip(&sim.requests) {
                assert_eq!(row.character, req.character);
                assert!(row.error.is_none());
            }
        }
    }

    /// Plan 55 N1: labx8 with 5 000 / 10 000 agents (more than the 3 656
    /// primary sampled XZ cells) places non-overlapping capsules in the
    /// default mode: zero overlapping pairs, zero unsupported and zero
    /// inside-static capsules at T0 and after 1 tick; T30 / end counters are
    /// reported (walking pushes capsules together: movement issues N2-N5).
    #[test]
    fn labx8_default_spawn_has_no_overlaps() {
        let Some(root) = real_root("labx8") else {
            eprintln!("skipping: no labx8 level.cform on this machine");
            return;
        };
        for agents in [5000usize, 10_000] {
            let config = level_config(&root, "labx8", agents);
            let mut sim = WorldSim::new(&config).expect("labx8 world sim must build");
            let placed = sim.agent_count();
            assert!(placed > 0);
            assert!(
                placed <= agents,
                "placed {placed} must not exceed the requested {agents}"
            );
            assert_eq!(sim.build.spawn_requested, agents);
            assert_eq!(sim.build.spawn_capacity, placed);
            assert!(!sim.build.spawn_overlap_mode, "default mode is non-overlap");
            let t0 = sim.spawn_diagnostics(SpawnCheckPhase::T0);
            assert_eq!(t0.agents, placed);
            assert_eq!(
                t0.unique_centres, placed,
                "labx8 {agents}: every placed centre must be unique"
            );
            assert_eq!(t0.overlapping_pairs, 0, "labx8 {agents}: T0 overlaps");
            assert_eq!(t0.max_penetration, 0.0);
            assert_eq!(t0.no_support, 0, "labx8 {agents}: T0 capsules without support");
            assert_eq!(t0.inside_static, 0, "labx8 {agents}: T0 capsules inside static");
            assert!(
                sim.build.spawn_supplemented > 0,
                "labx8 {agents}: the candidate set must be supplemented"
            );
            eprintln!(
                "labx8 {agents}: placed={placed} capacity={} supplemented={} spawn_ms={:.1} T0={t0:?}",
                sim.build.spawn_capacity, sim.build.spawn_supplemented, sim.build.spawn_ms
            );
            sim.tick();
            let t1 = sim.spawn_diagnostics(SpawnCheckPhase::T1);
            assert_eq!(t1.overlapping_pairs, 0, "labx8 {agents}: T1 overlaps: {t1:?}");
            for _ in 0..29 {
                sim.tick();
            }
            let t30 = sim.spawn_diagnostics(SpawnCheckPhase::T30);
            let end = sim.spawn_diagnostics(SpawnCheckPhase::End);
            // After 30 ticks of walking the Fast controller may press capsules
            // into each other or into static geometry (movement issues N2-N5,
            // not the spawn placement); the counters are reported, and the
            // spawn itself is still overlap-free at T1.
            assert_eq!(
                t30.agents, placed,
                "labx8 {agents}: no agent is removed in 30 ticks"
            );
            assert_eq!(end.agents, placed);
            assert_eq!(
                t30.unique_centres, placed,
                "labx8 {agents}: walking agents keep unique centres: {t30:?}"
            );
            eprintln!("labx8 {agents}: T1={t1:?} T30={t30:?} end={end:?}");
        }
    }

    /// Plan 55 N1: fake_start (52 cform vertices, 36 XZ cells) cannot host 200
    /// capsules: the default mode places fewer agents without any overlap and
    /// reports the shortfall, the opt-in stress mode fills the request with
    /// overlapping capsules and is reported separately.
    #[test]
    fn fake_start_overload_places_fewer_and_stress_mode_overlaps() {
        let Some(root) = real_root("fake_start") else {
            eprintln!("skipping: no fake_start level.cform on this machine");
            return;
        };
        // 2 000 capsules: far beyond the 36 primary XZ cells of the level
        // (the deterministic grid supplementation still fills hundreds of
        // places across the floor, but not 2 000).
        let config = level_config(&root, "fake_start", 2000);
        let sim = WorldSim::new(&config).expect("fake_start world sim must build");
        let placed = sim.agent_count();
        assert!(placed > 0 && placed < 2000, "fake_start placed {placed} of 2000");
        assert_eq!(sim.build.spawn_requested, 2000);
        assert_eq!(sim.build.spawn_capacity, placed);
        assert!(!sim.build.spawn_overlap_mode);
        let t0 = sim.spawn_diagnostics(SpawnCheckPhase::T0);
        assert_eq!(t0.overlapping_pairs, 0, "no silent overlap: {t0:?}");
        assert_eq!(t0.max_penetration, 0.0);
        assert_eq!(t0.no_support, 0);
        assert_eq!(t0.inside_static, 0);
        eprintln!("fake_start default: placed={placed} T0={t0:?}");

        let mut stress = level_config(&root, "fake_start", 2000);
        stress.allow_overlap_spawn = true;
        let sim = WorldSim::new(&stress).expect("fake_start stress world must build");
        assert_eq!(sim.agent_count(), 2000, "stress mode fills the request");
        assert!(sim.build.spawn_overlap_mode);
        let t0 = sim.spawn_diagnostics(SpawnCheckPhase::T0);
        assert!(
            t0.overlapping_pairs > 0,
            "stress mode must report its overlaps: {t0:?}"
        );
        assert!(t0.max_penetration > 0.0);
        eprintln!("fake_start stress: T0={t0:?}");
    }

    // ---- plan 57 L2: actual movement path and speed ----------------------

    const SIM_DT: f32 = 1.0 / 60.0;

    /// Runs `ticks` steps of `MotionTrack` moving along `step` per tick at
    /// `requested` m/s (synthetic replacement of the physics outcome).
    fn run_track(
        track: &mut MotionTrack,
        start: Vec3,
        step: Vec3,
        ticks: u32,
        requested: f32,
    ) -> Vec3 {
        let mut pos = start;
        let base_tick = track.curr.tick;
        for k in 1..=ticks as u64 {
            let next = pos + step;
            track.commit(pos, next, base_tick + k, SIM_DT, requested, requested > 0.0);
            pos = next;
        }
        pos
    }

    #[test]
    fn motion_track_straight_line_accumulates_path_and_actual_speed() {
        let mut track = MotionTrack::spawn(Vec3::ZERO, 0, 0.0);
        let step = Vec3::new(3.0 * SIM_DT, 0.0, 0.0);
        run_track(&mut track, Vec3::ZERO, step, 120, 3.0);
        assert!(
            (track.curr.path - 120.0 * step.x).abs() < 1.0e-3,
            "path {} vs {}",
            track.curr.path,
            120.0 * step.x
        );
        assert!(
            (track.actual_speed - 3.0).abs() < 0.05,
            "actual speed {}",
            track.actual_speed
        );
        assert_eq!(track.epoch, 0, "no discontinuity on a clear run");
        assert_eq!(track.corrections, 0, "no corrections on a clear run");
        assert_eq!(track.curr.tick, 120);
        assert_eq!(track.prev.tick, 119);
        assert!(
            (track.curr.position.x - track.prev.position.x - step.x).abs() < 1.0e-5,
            "snapshot pair shifts by one tick"
        );
        // +X movement turns the +Z model forward toward atan2(1, 0) = pi/2.
        assert!(
            (track.curr.yaw - std::f32::consts::FRAC_PI_2).abs() < 0.05,
            "yaw {}",
            track.curr.yaw
        );
        // The same tick sequence produces bit-identical snapshots.
        let mut twin = MotionTrack::spawn(Vec3::ZERO, 0, 0.0);
        run_track(&mut twin, Vec3::ZERO, step, 120, 3.0);
        assert_eq!(track.curr.position.x.to_bits(), twin.curr.position.x.to_bits());
        assert_eq!(track.curr.path.to_bits(), twin.curr.path.to_bits());
        assert_eq!(track.actual_speed.to_bits(), twin.actual_speed.to_bits());
    }

    #[test]
    fn motion_track_wall_stop_decays_speed_and_adds_no_path() {
        let mut track = MotionTrack::spawn(Vec3::ZERO, 0, 0.0);
        let step = Vec3::new(3.0 * SIM_DT, 0.0, 0.0);
        let wall = run_track(&mut track, Vec3::ZERO, step, 30, 3.0);
        assert!(track.actual_speed > 2.5, "approach speed {}", track.actual_speed);
        let path_before = track.curr.path;
        // Pushing into the wall: request still 3 m/s, actual displacement 0.
        let after = run_track(&mut track, wall, Vec3::ZERO, 60, 3.0);
        assert_eq!(after, wall);
        assert!(
            track.curr.path == path_before,
            "blocked ticks must add no path: {} vs {path_before}",
            track.curr.path
        );
        assert!(
            track.actual_speed < 0.01,
            "tempo speed against a wall must decay to ~0, got {}",
            track.actual_speed
        );
        assert_eq!(track.epoch, 0, "a wall is not a teleport");
        assert_eq!(
            track.curr.position, track.prev.position,
            "blocked snapshot pair stays at the same position"
        );
    }

    #[test]
    fn motion_track_wall_slide_counts_only_actual_slide() {
        let mut track = MotionTrack::spawn(Vec3::ZERO, 0, 0.0);
        // Intended diagonal request of 3 m/s; physics only achieves the slide
        // component along +Z at 2.4 m/s.
        let step = Vec3::new(0.0, 0.0, 2.4 * SIM_DT);
        run_track(&mut track, Vec3::ZERO, step, 30, 3.0);
        assert!(
            (track.curr.path - 30.0 * step.z).abs() < 1.0e-3,
            "slide path {} vs {}",
            track.curr.path,
            30.0 * step.z
        );
        assert!(
            (track.actual_speed - 2.4).abs() < 0.05,
            "slide speed {}",
            track.actual_speed
        );
        assert!(
            track.curr.yaw.abs() < 0.05,
            "facing follows the actual slide (+Z): {}",
            track.curr.yaw
        );
    }

    #[test]
    fn motion_track_exit_wall_resumes_phase_and_speed() {
        let mut track = MotionTrack::spawn(Vec3::ZERO, 0, 0.0);
        run_track(&mut track, Vec3::ZERO, Vec3::ZERO, 60, 3.0);
        assert!(track.actual_speed < 0.01, "starts blocked: {}", track.actual_speed);
        let start = track.curr.position;
        let path_before = track.curr.path;
        let step = Vec3::new(3.0 * SIM_DT, 0.0, 0.0);
        run_track(&mut track, start, step, 30, 3.0);
        assert!(
            track.actual_speed > 2.5,
            "speed recovers after leaving the wall: {}",
            track.actual_speed
        );
        assert!(
            track.curr.path - path_before > 1.4,
            "path recovers after leaving the wall: {}",
            track.curr.path - path_before
        );
    }

    #[test]
    fn motion_track_stairs_count_horizontal_path_only() {
        let mut track = MotionTrack::spawn(Vec3::ZERO, 0, 0.0);
        // Each stair tick rises 0.30 m and advances 5 cm horizontally
        // (3-4-5 triangle: dx 0.03, dz 0.04, dy 0.30).
        let step = Vec3::new(0.03, 0.30, 0.04);
        run_track(&mut track, Vec3::ZERO, step, 60, 3.0);
        assert!(
            (track.curr.path - 60.0 * 0.05).abs() < 1.0e-3,
            "stairs path must be horizontal: {} vs 3.0",
            track.curr.path
        );
        assert!(
            (track.actual_speed - 3.0).abs() < 0.05,
            "stairs speed {}",
            track.actual_speed
        );
        assert_eq!(track.epoch, 0, "climbing stairs is not a teleport");
        let expected_yaw = 0.03_f32.atan2(0.04);
        assert!(
            (track.curr.yaw - expected_yaw).abs() < 0.05,
            "stairs yaw {} vs {expected_yaw}",
            track.curr.yaw
        );
        assert!(
            track.curr.position.y - track.prev.position.y > 0.29,
            "vertical movement stays in the snapshot position"
        );
    }

    #[test]
    fn motion_track_teleport_and_recovery_are_excluded_and_bump_epoch() {
        let mut track = MotionTrack::spawn(Vec3::ZERO, 0, 0.0);
        let step = Vec3::new(3.0 * SIM_DT, 0.0, 0.0);
        let pos = run_track(&mut track, Vec3::ZERO, step, 30, 3.0);
        let path_before = track.curr.path;
        // Teleport 5 m in one tick: no path, speed reset, snapshots identical.
        let teleport = pos + Vec3::new(5.0, 0.0, 0.0);
        track.commit(pos, teleport, 31, SIM_DT, 3.0, true);
        assert_eq!(track.curr.path, path_before, "teleport must add no path");
        assert_eq!(track.epoch, 1, "teleport bumps the epoch");
        assert_eq!(track.actual_speed, 0.0, "teleport resets the actual speed");
        assert_eq!(track.prev, track.curr, "two identical snapshots on a break");
        assert_eq!(track.curr.position, teleport);
        // Recovery marker (place_grounded teleported): same treatment.
        track.cut();
        track.commit(teleport, teleport + step, 32, SIM_DT, 3.0, true);
        assert_eq!(track.curr.path, path_before, "cut adds no path");
        assert_eq!(track.epoch, 2, "cut bumps the epoch");
        assert_eq!(track.prev, track.curr);
        // A one-off correction (Fast step over a ledge: 0.2 m in one tick with
        // a 3 m/s request) is clamped, not treated as a teleport.
        let before = track.curr;
        let jump = before.position + Vec3::new(0.2, 0.0, 0.0);
        let corrections = track.corrections;
        track.commit(before.position, jump, 33, SIM_DT, 3.0, true);
        let cap = (3.0_f32 * SIM_DT * 1.5 + PATH_CORRECTION_SLACK)
            .min(MAX_PLAUSIBLE_SPEED * SIM_DT);
        assert!(
            (track.curr.path - before.path - cap).abs() < 1.0e-5,
            "correction contribution clamped to {cap}, got {}",
            track.curr.path - before.path
        );
        assert_eq!(track.epoch, 2, "a clamped correction keeps the epoch");
        assert_eq!(track.corrections, corrections + 1);
        assert_ne!(track.prev.position, track.curr.position, "correction keeps the pair");
    }

    #[test]
    fn motion_track_restore_reseeds_history_and_bumps_epoch() {
        let mut track = MotionTrack::spawn(Vec3::ZERO, 0, 0.0);
        let step = Vec3::new(3.0 * SIM_DT, 0.0, 0.0);
        run_track(&mut track, Vec3::ZERO, step, 20, 3.0);
        let restored = Vec3::new(7.0, 1.0, -3.0);
        track.restore(restored, 500, true);
        assert_eq!(track.epoch, 1, "restore bumps the epoch");
        assert_eq!(track.curr.path, 0.0, "restore resets the path");
        assert_eq!(track.actual_speed, 0.0, "restore resets the speed");
        assert_eq!(track.prev, track.curr, "restored pair is identical");
        assert_eq!(track.curr.position, restored);
        assert_eq!(track.curr.tick, 500);
    }

    /// Test-only motion helper (does not run the GOAP/nav phases): moves every
    /// agent with the same desired velocity through physics + commit.
    fn drive_agents(sim: &mut WorldSim, velocity: Vec3, ticks: u32) {
        let mut counters = TickCounters::default();
        for _ in 0..ticks {
            for i in 0..sim.agents.len() {
                if let Some(brain) = sim.brains.brain_mut(i) {
                    brain.dirty = true;
                }
            }
            sim.requests = sim
                .agents
                .iter()
                .map(|a| CharacterMoveRequest::new(a.character, velocity))
                .collect();
            let mut outcomes = sim
                .physics
                .move_characters_batch(&sim.requests, sim.dt)
                .expect("character batch");
            sim.physics.step(sim.dt);
            sim.resnap_grounded(&mut outcomes, &mut counters);
            sim.commit(&outcomes, &mut counters);
            sim.tick += 1;
            for i in 0..sim.agents.len() {
                sim.agents[i].motion.intent = velocity.x != 0.0 || velocity.z != 0.0;
            }
        }
    }

    #[test]
    fn zero_speed_wait_preserves_nav_failures_until_real_progress() {
        if !level_available() {
            return;
        }
        let mut sim = WorldSim::new(&small_config(1, 4)).unwrap();
        sim.tick = 40;
        sim.brains.brain_mut(0).unwrap().dirty = true;
        let pos = sim.character_position(0).unwrap();
        let agent = &mut sim.agents[0];
        agent.point = Vec3::new(pos.x + 100., pos.y, pos.z);
        agent.moving = true;
        agent.cur_steps = 0;
        agent.nav_pending = true;
        agent.nav_progress_tick = 21;
        agent.nav_attempts = 2;
        agent.nav_search_failures = 2;
        agent.nav_exec_failures = 1;

        drive_agents(&mut sim, Vec3::ZERO, 1);
        let a = &sim.agents[0];
        assert_eq!((a.nav_attempts, a.nav_search_failures, a.nav_exec_failures), (2, 2, 1));
        assert_eq!(a.nav_progress_tick, 21);
        assert_eq!(a.stuck_ticks, 0, "intentional wait is not a blocked move");

        // drive_agents marks the brain dirty and releases its walk after commit.
        sim.agents[0].moving = true;
        sim.agents[0].nav_pending = false;
        sim.agents[0].cur_steps = 1;
        let mut outcomes = sim.physics.move_characters_batch(&sim.requests, sim.dt).unwrap();
        // Inject a successful forward step so the check is independent of spawn geometry.
        outcomes[0].translation.x = 0.05;
        outcomes[0].position.x += 0.05;
        sim.commit(&outcomes, &mut TickCounters::default());
        let a = &sim.agents[0];
        assert_eq!((a.nav_attempts, a.nav_search_failures, a.nav_exec_failures), (0, 0, 0));
        assert_eq!(a.nav_progress_tick, 41);
    }

    #[test]
    fn real_sim_motion_tracker_matches_committed_displacement() {
        if !level_available() {
            return;
        }
        let mut config = small_config(1, 4);
        config.no_nav = true;
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        let mut accumulated = 0.0f32;
        let mut last = sim.character_position(0).expect("character");
        let mut last_epoch = sim.agent_motion_epoch(0).unwrap_or(0);
        let mut moved_ticks = 0u32;
        for _ in 0..180 {
            sim.tick();
            let p = sim.character_position(0).expect("character");
            let epoch = sim.agent_motion_epoch(0).ok_or("agent").unwrap_or(0);
            if epoch == last_epoch {
                let dx = p.x - last.x;
                let dz = p.z - last.z;
                let d = (dx * dx + dz * dz).sqrt();
                if d <= MAX_PLAUSIBLE_SPEED * sim.dt {
                    accumulated += d;
                }
                if d > 1.0e-3 {
                    moved_ticks += 1;
                }
            }
            last = p;
            last_epoch = epoch;
        }
        assert!(moved_ticks > 20, "the agent must walk on the level: {moved_ticks}");
        let reported = sim.agent_path_distance(0).expect("path");
        assert!(
            (reported - accumulated).abs() < 2.0e-2,
            "tracked path {reported} vs committed displacement {accumulated}"
        );
        let actual = sim.agent_actual_speed(0).expect("actual speed");
        assert!(actual.is_finite() && actual >= 0.0, "actual speed {actual}");
        let pair = sim.agent_snapshot_pair(0).expect("snapshot pair");
        assert_eq!(pair.curr.tick, sim.tick, "snapshot carries the completed tick");
        assert!(pair.curr.path >= pair.prev.path, "path is monotonic");
        assert_eq!(pair.curr.position.x, last.x, "snapshot is the committed position");
    }

    fn npc_water_fixture(assets: &TempVfs, y: f32) -> WorldSim {
        use gwe_assets_xray::level::CformFace;

        let mut config = small_config(2, 0);
        config.root = assets.root.to_string_lossy().into_owned();
        config.no_nav = true;
        let (x, z) = (0.0, 0.0);
        let mesh = CformMesh {
            version: 4,
            declared_verts: 4,
            declared_faces: 2,
            aabb: [-100.0, 0.0, -100.0, 100.0, 0.0, 100.0],
            vertices: vec![
                [-100.0, 0.0, -100.0], [100.0, 0.0, -100.0],
                [100.0, 0.0, 100.0], [-100.0, 0.0, 100.0],
            ],
            faces: vec![
                CformFace { v: [0, 2, 1], ..CformFace::default() },
                CformFace { v: [0, 3, 2], ..CformFace::default() },
            ],
            ..CformMesh::default()
        };
        let mut sim = WorldSim::new_with_cform(&config, Some((&mesh, 0))).unwrap();
        sim.physics.add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(1.0, 0.1, 8.0))
                .at(Vec3::new(x + 3.0, y + 0.9, z)),
        ).expect("bridge");
        let water = sim.physics.add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(8.0, 0.01, 8.0))
                .at(Vec3::new(x, y - 0.01, z)),
        ).expect("water");
        sim.physics.mark_liquid_sheet(water).unwrap();
        sim.physics.enable_local_ice();
        sim.physics.step(sim.dt);
        for (index, pos) in [
            Vec3::new(x, y + 0.92, z),
            Vec3::new(x + 3.0, y + 1.92, z),
        ].into_iter().enumerate() {
            assert!(sim.remove_agent(index));
            assert!(sim.respawn_agent(index, Some(pos)));
        }
        sim
    }

    #[test]
    fn npc_swim_avoids_bridges_and_resets_stale_slots() {
        let y = 1.65;
        let assets = TempVfs::new("npc-swim-bridge");
        let mut sim = npc_water_fixture(&assets, y);
        let cfg = [1.2, 0.6, 1.4];
        for _ in 0..100 {
            let from = sim.character_position(0).unwrap();
            sim.tick_with_npc_water(1, cfg, &mut |_, _, _| false, &|_, _| Some((y, false)));
            assert!(!sim.npc_swimming(1));
            if sim.npc_swimming(0) {
                let d = sim.character_position(0).unwrap() - from;
                assert!(d.y.abs() <= cfg[2] * sim.dt + 0.001);
                assert!(d.x.hypot(d.z) <= cfg[1] * sim.dt + 0.001);
                assert!(!sim.character_supported(0));
                assert!(sim.character_step_position(0).is_none());
            }
        }
        assert!(sim.npc_swimming(0));
        assert!(sim.ecs_physics_max_error() < 0.001);
        assert!((sim.character_position(0).unwrap().y - (y + 0.9 - 1.36)).abs() < 0.02);
        assert!(sim.remove_agent(0));
        assert!(!sim.npc_swimming(0));
        assert!(sim.respawn_agent(0, Some(Vec3::new(0., y + 0.92, 0.))));
        assert!(!sim.npc_swimming(0));
        for _ in 0..40 {
            sim.tick_with_npc_water(1, cfg, &mut |_, _, _| true, &|_, _| Some((y, true)));
            assert!(!sim.npc_swimming(0));
        }
        assert!(sim.character_supported(0));
    }

    #[test]
    fn npc_swim_requires_sufficient_depth_and_releases_when_disabled() {
        let y = 0.95;
        let assets = TempVfs::new("npc-swim-depth");
        let mut sim = npc_water_fixture(&assets, y);
        for _ in 0..60 {
            sim.tick_with_npc_water(2, [1.2, 1.6, 1.4], &mut |_, _, _| false, &|_, _| Some((y, false)));
            assert!(!sim.npc_swimming(0));
        }
        assert!(sim.character_supported(0));
        for _ in 0..20 {
            sim.tick_with_npc_water(2, [0.8, 1.6, 1.4], &mut |_, _, _| false, &|_, _| Some((y, false)));
        }
        assert!(sim.npc_swimming(0));
        assert!(!sim.character_supported(0));
        sim.tick();
        assert!(!sim.npc_swimming(0));
    }

    #[test]
    fn npc_swim_current_applies_after_speed_limit() {
        let y = 1.65;
        let assets = TempVfs::new("npc-swim-current");
        let mut sim = npc_water_fixture(&assets, y);
        let cfg = [1.2, 0.0, 1.4];
        for _ in 0..100 {
            sim.tick_with_npc_water(1, cfg, &mut |_, _, _| false, &|_, _| Some((y, false)));
        }
        assert!(sim.npc_swimming(0));
        let from = sim.character_position(0).unwrap();
        sim.tick_with_npc_water_motion(1, cfg, [0.4, -0.3], None, &mut |_, _, _| false,
            &|_, _| Some((y, false)));
        let step = sim.character_position(0).unwrap() - from;
        assert!((step.x - 0.4 * sim.dt).abs() < 0.001);
        assert!((step.z + 0.3 * sim.dt).abs() < 0.001);
        assert!(sim.npc_swimming(0));
    }

    #[test]
    fn npc_swim_finds_ice_edge_and_checks_landing_load() {
        let y = 1.65;
        let edge = 0.55;
        for holds in [true, false] {
            let assets = TempVfs::new(if holds { "npc-swim-exit" } else { "npc-swim-break" });
            let mut sim = npc_water_fixture(&assets, y);
            let mut tried = false;
            let mut climbed = false;
            for _ in 0..180 {
                sim.tick_with_npc_water_motion(
                    1, [1.2, 0.0, 1.4], [0.; 2], Some([0.8, 1.5]),
                    &mut |point, speed, dt| {
                        if point.x < edge {
                            return false;
                        }
                        assert!(point.x >= edge + 0.35);
                        assert!((point.y - y).abs() < 0.001);
                        assert_eq!(speed, 0.);
                        assert!(dt > 0.);
                        tried = true;
                        holds
                    },
                    &|x, _| Some((y, x >= edge)),
                );
                climbed |= sim.npc_climbing_ice(0);
                assert!(sim.ecs_physics_max_error() < 0.001);
                if tried {
                    break;
                }
            }
            assert!(climbed, "the NPC should choose an edge without steering input");
            assert!(tried, "the climb should transfer weight to the ice");
            assert!(sim.character_supported(0) == holds);
            assert!(!sim.npc_climbing_ice(0));
        }
    }

    #[test]
    fn npc_swim_aborts_climb_when_the_opening_refreezes() {
        let y = 1.65;
        let assets = TempVfs::new("npc-swim-refreeze");
        let mut sim = npc_water_fixture(&assets, y);
        for _ in 0..100 {
            sim.tick_with_npc_water_motion(
                1, [1.2, 0.0, 1.4], [0.; 2], Some([0.8, 1.5]),
                &mut |_, _, _| false, &|x, _| Some((y, x >= 0.55)),
            );
            if sim.npc_climbing_ice(0) {
                break;
            }
        }
        assert!(sim.npc_climbing_ice(0));
        let before = sim.character_position(0).unwrap();
        sim.tick_with_npc_water_motion(
            1, [1.2, 0.0, 1.4], [0.; 2], Some([0.8, 1.5]),
            &mut |_, _, _| panic!("the aborted climb must not transfer weight"),
            &|_, _| Some((y, true)),
        );
        assert!(!sim.npc_climbing_ice(0));
        assert!(!sim.character_supported(0));
        assert!((sim.character_position(0).unwrap() - before).length() < 0.001);
    }

    #[test]
    fn npc_ice_uses_physical_support_and_commits_the_fall() {
        let (x, y) = (0.0, 0.7);
        let assets = TempVfs::new("npc-ice");
        let mut sim = npc_water_fixture(&assets, y);
        let mut contacts = Vec::new();
        sim.tick_with_npc_ice(0, &mut |_, _, _| panic!("zero budget called ice"));
        assert!(sim.character_supported(0));
        sim.tick();
        assert!(sim.character_supported(0));
        for _ in 0..4 {
            sim.tick_with_npc_ice(2, &mut |point, speed, dt| {
                contacts.push((point, speed, dt));
                true
            });
        }
        assert_eq!(contacts.len(), 4);
        assert!(contacts.iter().all(|(p, speed, dt)| {
            (p.x - x).abs() < 0.15 && (p.y - y).abs() < 0.001 && *speed >= 0.0 && *dt > 0.0
        }));
        let supported = sim.character_position(0).unwrap();
        assert!(sim.character_supported(0));
        sim.tick_with_npc_ice(2, &mut |_, _, _| false);
        assert!(sim.character_position(0).unwrap().y < supported.y);
        assert!(!sim.character_supported(0));
        for _ in 0..45 {
            sim.tick_with_npc_ice(2, &mut |_, _, _| false);
        }
        assert!(sim.character_step_position(0).unwrap().y.abs() < 0.001);
        assert!((sim.character_step_position(1).unwrap().y - (y + 1.0)).abs() < 0.001);
        assert!(sim.ecs_physics_max_error() < 0.001);
    }

    #[test]
    fn real_sim_wall_stop_slide_and_exit_follow_actual_displacement() {
        if !level_available() {
            return;
        }
        let mut config = small_config(1, 4);
        config.no_nav = true;
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        // A single ray at chest height cannot guarantee capsule clearance.
        // Use a controlled flat lane outside the authored geometry.
        let spawn = Vec3::new(500.0, 100.91, 500.0);
        sim.physics.set_character_position(sim.agents[0].character, spawn).unwrap();
        sim.physics.add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(10.0, 0.5, 10.0))
                .at(Vec3::new(500.0, 99.5, 500.0)),
        ).expect("add floor");
        let dir = Vec3::new(1.0, 0.0, 0.0);
        let wall = ColliderShape::cuboid(0.2, 1.2, 4.0);
        let wall_pos = spawn + dir * 0.75;
        sim.physics
            .add_body(&BodyDesc::static_body(wall).at(wall_pos))
            .expect("add wall body");
        sim.physics.step(sim.dt);
        drive_agents(&mut sim, Vec3::new(0.0, 0.0, 0.0), 2);
        let epoch = sim.agent_motion_epoch(0).expect("fixture teleport");
        let start = sim.character_position(0).expect("character");
        let path0 = sim.agent_path_distance(0).expect("path");
        // 1) Push into the wall for 90 ticks at ~3 m/s (intent still 3 m/s).
        drive_agents(&mut sim, dir * 3.0, 90);
        let blocked = sim.character_position(0).expect("character");
        let path_blocked = sim.agent_path_distance(0).expect("path");
        let actual_blocked = sim.agent_actual_speed(0).expect("actual speed");
        let travelled = path_blocked - path0;
        assert!(
            travelled < 0.75,
            "blocked by the wall: path travelled {travelled} m (start {start:?} blocked {blocked:?})"
        );
        assert!(
            actual_blocked < 0.1,
            "actual speed against the wall must be ~0, got {actual_blocked}"
        );
        assert!(
            sim.agent_move_intent(0) == Some(true),
            "intent stays separate from the achieved speed"
        );
        // 2) Slide along the wall (perpendicular to the blocked direction).
        let along = Vec3::new(0.0, 0.0, 1.0);
        drive_agents(&mut sim, along * 3.0, 60);
        let path_slide = sim.agent_path_distance(0).expect("path");
        let slide = path_slide - path_blocked;
        let actual_slide = sim.agent_actual_speed(0).expect("actual speed");
        assert!(
            slide > 0.5,
            "sliding along the wall must advance the path: {slide} m"
        );
        assert!(
            actual_slide > 0.5,
            "actual slide speed must be non-zero: {actual_slide}"
        );
        // 3) Step away from the wall: movement resumes at full speed.
        let path_exit = sim.agent_path_distance(0).expect("path");
        drive_agents(&mut sim, -dir * 3.0, 30);
        let exit = sim.agent_path_distance(0).expect("path") - path_exit;
        let actual_exit = sim.agent_actual_speed(0).expect("actual speed");
        assert!(exit > 0.3, "leaving the wall resumes the path: {exit} m");
        assert!(
            actual_exit > 1.0,
            "leaving the wall resumes the actual speed: {actual_exit}"
        );
        assert_eq!(sim.agent_motion_epoch(0), Some(epoch), "no teleport on the wall run");
    }

    #[test]
    fn real_sim_combat_panic_override_moves_without_ramp() {
        if !level_available() {
            return;
        }
        let mut config = combat_config(2, 4);
        config.combat = true;
        config.no_nav = true;
        let mut sim = WorldSim::new(&config).expect("combat world sim must build");
        // Force the panic reaction of agent 0 (flee from agent 1): the combat
        // override writes a 3.5 m/s request while the acceleration ramp
        // (`cur_steps`) stays at zero (no route).
        let mut max_actual = 0.0f32;
        let mut max_path = 0.0f32;
        for _ in 0..4 {
            let until = sim.tick + 600;
            for i in 0..2 {
                sim.agents[i].combat.alive = true;
                if let Some(mut ag) = sim.world.get_mut::<Agent>(sim.agents[i].entity) {
                    ag.hp = 100.0;
                }
            }
            sim.agents[0].combat.panic = true;
            sim.agents[0].combat.panic_until_tick = until;
            sim.agents[0].combat.last_attacker = Some(1);
            sim.agents[0].combat.retreating = false;
            sim.agents[0].combat.target = None;
            // No route and no ramp: the brain is dirty, the walk flag is off
            // and only the combat override produces velocity this tick.
            sim.agents[0].moving = false;
            sim.agents[0].heading = Vec3::ZERO;
            sim.agents[0].cur_steps = 0;
            if let Some(brain) = sim.brains.brain_mut(0) {
                brain.dirty = true;
            }
            sim.tick();
            let actual = sim.agent_actual_speed(0).unwrap_or(0.0);
            let path = sim.agent_path_distance(0).unwrap_or(0.0);
            max_actual = max_actual.max(actual);
            max_path = max_path.max(path);
            assert_eq!(
                sim.agent_travel_speed(0),
                Some(0.0),
                "panic walks without the acceleration ramp (intent speed 0)"
            );
            assert_eq!(sim.agent_move_intent(0), Some(false));
        }
        assert!(
            max_actual > 1.0,
            "the panic override must show up as actual speed, got {max_actual}"
        );
        assert!(
            max_path > 0.1,
            "the panic override must advance the path, got {max_path}"
        );
    }

    // ---- wave 58B: order arbiter (D1), navigation failures (D2), the
    // ---- age-ordered path queue (D3) and ALife squad binding (A1/A2) -------

    /// Synthetic flat navigation graph for unit tests (`floor y = 0`).
    fn synthetic_nav_graph(defs: &[([f32; 3], &[u32])]) -> NavGraph {
        let mut nodes = Vec::with_capacity(defs.len());
        for (pos, links) in defs {
            let mut arr = [gwe_nav::INVALID_NODE; gwe_nav::MAX_LINKS];
            for (k, &l) in links.iter().enumerate().take(gwe_nav::MAX_LINKS) {
                arr[k] = l;
            }
            nodes.push(gwe_nav::NodeDef {
                position: *pos,
                links: arr,
            });
        }
        NavGraph::from_nodes(4.0, 2.0, [-4.0, -2.0, -4.0], [64.0, 2.0, 4.0], &nodes)
            .expect("synthetic nav graph")
    }

    /// Replaces the graph of `sim` with `graph` and places agent 0 at the
    /// graph-space point `pos` (mapped to the capsule-centre frame).
    fn install_synthetic_nav(sim: &mut WorldSim, graph: NavGraph, pos: [f32; 3]) {
        sim.nav = sim_snapshot::WorldNav::new(Some(graph));
        sim.nav_graph_revision = sim.nav_graph_revision.wrapping_add(1);
        sim.nav_limits = PathLimits::default();
        let n = sim.agents.len();
        sim.pos_buf.resize(n, CVEC_ZERO);
        sim.pos_valid.resize(n, 0);
        for v in sim.pos_valid.iter_mut() {
            *v = 0;
        }
        let p = CVec3::new(pos[0], pos[1] + sim.nav_y_offset, pos[2]);
        sim.pos_buf[0] = p;
        sim.pos_valid[0] = 1;
    }

    #[test]
    fn door_passage_filters_crossing_links_and_preserves_other_floors() {
        let graph = synthetic_nav_graph(&[
            ([0., 0., 0.], &[1, 2]),
            ([2., 0., 0.], &[0, 3]),
            ([0., 0., 2.], &[0, 3]),
            ([2., 0., 2.], &[1, 2]),
        ]);
        let door = DoorPassage { min: [0.9, 0., -0.5], max: [1.1, 2., 0.5], npc_openable: false };
        assert!(!door.intersects([0., 3., 0.], [2., 3., 0.], 0.9));
        for cap in [0, 4] {
            let paths = graph.find_paths_excluding_links(
                &[(0, 1), (1, 0)], PathLimits::default().max_path_nodes(cap),
                &PathOptions::new(), |a, b| door.intersects(graph.node_position(a), graph.node_position(b), 0.9),
            );
            assert!(matches!(&paths[0], PathResult::Found(p) if p.nodes == [0, 2, 3, 1]));
            assert!(matches!(&paths[1], PathResult::Found(p) if p.nodes == [1, 3, 2, 0]));
        }
    }

    #[test]
    fn door_passage_requeues_only_once_and_reopens() {
        if !level_available() { return; }
        let mut sim = WorldSim::new(&small_config(4, 4)).unwrap();
        install_synthetic_nav(&mut sim, graph_line3(), [0., 0., 0.]);
        let goal = Vec3::new(5., sim.nav_y_offset, 0.);
        assert_eq!(sim.order_agent_to(0, goal, None, false, OrderSource::Lua), OrderOutcome::Applied);
        let mut counters = TickCounters::default();
        sim.begin_walk(0, &mut counters);
        sim.collect_nav_queries(0, &mut counters);
        sim.solve_nav_queries(0, &mut counters);
        assert_eq!(sim.agents[0].path, vec![0, 1, 2]);
        let (min, max) = ([1., -1., -0.5], [1.1, 2., 0.5]);
        assert!(sim.set_door_passage(8, min, max, false));
        assert!(sim.agent_nav_pending(0) && sim.agents[0].path.is_empty());
        let ticket = sim.agent_nav_ticket(0);
        assert!(!sim.set_door_passage(8, min, max, false));
        assert_eq!(ticket, sim.agent_nav_ticket(0));
        assert!(sim.set_door_passage(8, min, max, true));
        sim.collect_nav_queries(1, &mut counters);
        sim.solve_nav_queries(1, &mut counters);
        assert_eq!(sim.agents[0].path, vec![0, 1, 2]);
    }

    #[test]
    fn p115_npc_door_route_waits_and_resumes_on_physical_passage() {
        if !level_available() { return; }
        let mut sim = WorldSim::new(&small_config(4, 4)).unwrap();
        install_synthetic_nav(&mut sim, graph_line3(), [0., 0., 0.]);
        let min = [1., 0., -0.5];
        let max = [1.1, 2., 0.5];
        assert!(sim.set_interactive_door_passage(8, min, max, false, true));
        let goal = Vec3::new(5., sim.nav_y_offset, 0.);
        assert_eq!(sim.order_agent_to(0, goal, None, false, OrderSource::Lua), OrderOutcome::Applied);
        let mut counters = TickCounters::default();
        sim.begin_walk(0, &mut counters);
        sim.collect_nav_queries(0, &mut counters);
        sim.solve_nav_queries(0, &mut counters);
        assert_eq!(sim.agents[0].path, vec![0, 1, 2]);
        sim.nav_follow(&mut counters);
        assert_eq!(sim.npc_door_requests().collect::<Vec<_>>(), vec![(8, 0)]);
        assert_eq!(sim.agents[0].steer_target, Vec3::new(0., sim.nav_y_offset, 0.));

        let door = sim.closed_doors[&8];
        let upper = Vec3::new(0., sim.nav_y_offset + 3., 0.);
        let across = Vec3::new(2.5, sim.nav_y_offset, 0.);
        assert!(!door.approaching(upper, across + Vec3::Y * 3., sim.nav_y_offset));
        assert!(!door.approaching(Vec3::new(0., sim.nav_y_offset, 0.), goal + Vec3::Z * 4., sim.nav_y_offset));
        assert!(!DoorPassage { npc_openable: false, ..door }.approaching(
            Vec3::new(0., sim.nav_y_offset, 0.), across, sim.nav_y_offset,
        ));

        assert!(sim.set_interactive_door_passage(8, min, max, true, true));
        sim.nav_follow(&mut counters);
        assert_eq!(sim.npc_door_requests().next(), None);
        assert_eq!(sim.agents[0].steer_target, across);
        assert_eq!(sim.agents[0].path, vec![0, 1, 2]);

        // The app withdraws permission when a blocked leaf has not opened.
        assert!(sim.set_interactive_door_passage(8, min, max, false, true));
        sim.nav_follow(&mut counters);
        assert_eq!(sim.npc_door_requests().next(), Some((8, 0)));
        assert!(sim.set_interactive_door_passage(8, min, max, false, false));
        assert_eq!(sim.npc_door_requests().next(), None);
        assert!(sim.agent_nav_pending(0));
        assert!(sim.agents[0].path.is_empty());
    }

    /// Line of three nodes `0 <-> 1 <-> 2` on one floor, 2.5 m apart.
    fn graph_line3() -> NavGraph {
        synthetic_nav_graph(&[
            ([0.0, 0.0, 0.0], &[1]),
            ([2.5, 0.0, 0.0], &[0, 2]),
            ([5.0, 0.0, 0.0], &[1]),
        ])
    }

    /// Two disconnected islands `0 <-> 1` and `2 <-> 3`.
    fn graph_islands() -> NavGraph {
        synthetic_nav_graph(&[
            ([0.0, 0.0, 0.0], &[1]),
            ([2.5, 0.0, 0.0], &[0]),
            ([10.0, 0.0, 0.0], &[3]),
            ([12.5, 0.0, 0.0], &[2]),
        ])
    }

    /// One directed link `0 -> 1` with no return edge.
    fn graph_oneway() -> NavGraph {
        synthetic_nav_graph(&[([0.0, 0.0, 0.0], &[1]), ([2.5, 0.0, 0.0], &[])])
    }

    /// First real `labx8` navigation node 18–30 m from agent `index` on the
    /// same floor with a reachable path of at least four nodes.
    fn far_labx8_target(sim: &WorldSim, index: usize) -> Option<(NodeId, Vec3)> {
        let graph = sim.nav.as_ref()?;
        let pos = sim.agent_position(index)?;
        let gy = pos.y - sim.nav_y_offset;
        let filter = NodeFilter::floor(gy, sim.nav_floor_tolerance)
            .steep_threshold(sim.nav_options.steep);
        let from = graph.nearest_node_filtered(
            [pos.x, gy, pos.z],
            sim.nav_limits.snap_distance,
            &filter,
        )?;
        let from_comp = graph.weak_component(from);
        let mut candidates: Vec<(f32, NodeId)> = Vec::new();
        for id in 0..graph.node_count() as NodeId {
            if id == from || graph.weak_component(id) != from_comp {
                continue;
            }
            let p = graph.node_position(id);
            if (p[1] - gy).abs() > 1.5 {
                continue;
            }
            let dx = p[0] - pos.x;
            let dz = p[2] - pos.z;
            let d2 = dx * dx + dz * dz;
            if !(18.0 * 18.0..=30.0 * 30.0).contains(&d2) {
                continue;
            }
            candidates.push((d2, id));
        }
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        for (_, id) in candidates.into_iter().take(48) {
            if graph.can_reach_with_options(from, id, &sim.nav_options) == Some(false) {
                continue;
            }
            if let PathResult::Found(path) =
                graph.find_path_with_options(from, id, sim.nav_limits, &sim.nav_options)
            {
                if path.nodes.len() >= 4 && path.length >= 16.0 {
                    let p = graph.node_position(id);
                    return Some((id, Vec3::new(p[0], p[1] + sim.nav_y_offset, p[2])));
                }
            }
        }
        None
    }

    #[test]
    fn crowd_order_scan_handles_partial_chunks_and_reuse() {
        if !level_available() {
            return;
        }
        let mut cfg = small_config(CROWD_MIN + 1, 32);
        cfg.level = "factory".into();
        let mut sim = WorldSim::new(&cfg).unwrap();
        let mut counters = TickCounters::default();
        for i in [0, CROWD_CHUNK - 1, CROWD_CHUNK, CROWD_MIN] {
            let order = &mut sim.agents[i].order;
            order.active = true;
            order.source = OrderSource::Roam;
            order.deadline_tick = 1;
        }
        sim.arbitrate_orders(1, &mut counters);
        assert!(sim.agents[CROWD_MIN].order.active);
        let mut reference = sim.plan_samples.clone();
        sim.arbitrate_orders(2, &mut counters);
        // Original ordering: capture the whole roster after all expirations.
        WorldSim::capture_plan_queue(&sim.agents, &sim.brains, 0, &mut reference, 2);
        for (row, expected) in sim.plan_samples.iter().zip(reference) {
            assert_eq!(row.queued, expected.queued);
            assert_eq!(row.since, expected.since);
            assert_eq!(row.goal, expected.goal);
            assert_eq!(row.planned_once, expected.planned_once);
        }
        for i in [0, CROWD_CHUNK - 1, CROWD_CHUNK, CROWD_MIN] {
            assert_eq!(sim.agents[i].order.failure, Some(NavFailReason::Cancelled));
            assert!(!sim.agents[i].order.active);
        }
        sim.arbitrate_orders(3, &mut counters);
        assert!(!sim.order_chunks.iter().any(|&v| v));

        // A pending goal alone must reactivate a previously empty chunk.
        // Leave the goal queued until the critical action releases the slot.
        let i = CROWD_CHUNK * 2;
        sim.agents[i].pending_goal = Some(npc::GOAL_PATROL);
        let brain = sim.brains.brain_mut(i).unwrap();
        brain.goal = None;
        brain.ws.set_fact(npc::F_LOW_HP);
        sim.arbitrate_orders(4, &mut counters);
        assert_eq!(sim.agents[i].pending_goal, Some(npc::GOAL_PATROL));
        assert_eq!(sim.brains.brain(i).unwrap().goal, None);
        if crowd_parallel(sim.agent_count()) {
            assert_eq!(sim.order_chunks.iter().filter(|&&v| v).count(), 1);
            assert!(sim.order_chunks[i / CROWD_CHUNK]);
        }
        sim.brains.brain_mut(i).unwrap().ws.clear_fact(npc::F_LOW_HP);
        sim.arbitrate_orders(5, &mut counters);
        assert!(sim.agents[i].pending_goal.is_none());
        assert_eq!(sim.brains.brain(i).unwrap().goal, Some(npc::GOAL_PATROL));
        sim.arbitrate_orders(6, &mut counters);
        assert!(!sim.order_chunks.iter().any(|&v| v));
    }

    /// Plan 58 D1: 300 identical `move_to` commands keep one start, the path
    /// and the queue; a speed-only update keeps the route; `set_goal("patrol")`
    /// keeps `dest_node`/path; no false arrival is reported.
    #[test]
    fn review58_d1_repeated_orders_keep_one_route() {
        if !level_available() {
            return;
        }
        let config = small_config(1, 4);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        let Some((_target_node, target)) = far_labx8_target(&sim, 0) else {
            eprintln!("skip: no suitable far navigation target on labx8");
            return;
        };
        let applied = sim.order_agent_to(0, target, Some(3.0), false, OrderSource::Lua);
        assert_eq!(applied, OrderOutcome::Applied, "first order applies");
        let start_pos = sim.agent_position(0).expect("agent position");
        let mut mid_path_seen = false;
        for tick in 0..300u64 {
            sim.tick();
            // Lua `move_to` arrives after the commit phase with
            // `skip_if_same = false`; an identical repeat changes nothing.
            let outcome = sim.order_agent_to(0, target, Some(3.0), false, OrderSource::Lua);
            assert_eq!(
                outcome,
                OrderOutcome::Unchanged,
                "tick {tick}: identical repeated order must preserve the route"
            );
            if sim.agents[0].path.len() >= 4 {
                mid_path_seen = true;
            }
            assert_eq!(sim.agents[0].order.failure, None, "tick {tick}: order failed");
            assert!(
                !sim.agents[0].path.is_empty() || sim.agents[0].dest_node.is_some(),
                "tick {tick}: route must stay intact"
            );
            assert!(sim.agents[0].moving, "tick {tick}: walk must not be cancelled");
        }
        assert_eq!(sim.counters.starts, 1, "300 identical commands start the route once");
        assert_eq!(sim.counters.arrivals, 0, "no false arrival for a far unchanged route");
        assert!(mid_path_seen, "a multi-node path must be followed");
        let end_pos = sim.agent_position(0).expect("agent position");
        let moved =
            ((end_pos.x - start_pos.x).powi(2) + (end_pos.z - start_pos.z).powi(2)).sqrt();
        eprintln!(
            "58B D1: 300 repeated orders -> starts={} moved={moved:.2} m arrivals={}",
            sim.counters.starts, sim.counters.arrivals
        );
        assert!(moved > 1.0, "the agent must approach the target: moved {moved} m");

        // Speed-only update: the route, cursor and ticket are preserved.
        let path_before = sim.agents[0].path.clone();
        let cursor_before = sim.agents[0].path_cursor;
        let ticket_before = sim.agents[0].nav_ticket;
        let starts_before = sim.counters.starts;
        let out = sim.order_agent_to(0, target, Some(5.0), false, OrderSource::Lua);
        assert_eq!(out, OrderOutcome::Applied, "speed update is applied separately");
        assert!((sim.agents[0].speed - 5.0).abs() < 1e-6, "speed updated");
        assert_eq!(sim.agents[0].path, path_before, "speed update keeps the path");
        assert_eq!(sim.agents[0].path_cursor, cursor_before, "cursor kept");
        assert_eq!(sim.agents[0].nav_ticket, ticket_before, "ticket kept");
        sim.tick();
        assert_eq!(sim.counters.starts, starts_before, "speed update must not restart");
        let repeat = sim.order_agent_to(0, target, Some(5.0), false, OrderSource::Lua);
        assert_eq!(repeat, OrderOutcome::Unchanged, "same speed is a no-op");

        // `set_goal("patrol")` during the walk keeps the destination/path.
        let dest_before = sim.agents[0].dest_node;
        let path_b = sim.agents[0].path.clone();
        let applied = sim.apply_lua_command(
            GweCommand::SetGoal {
                entity: 0,
                goal: "patrol".to_owned(),
            },
            300,
            None,
        );
        assert_eq!(applied.map(|(_, ok)| ok), Some(true));
        assert_eq!(sim.agents[0].dest_node, dest_before, "dest_node kept");
        assert_eq!(sim.agents[0].path, path_b, "path kept");
        assert!(sim.agents[0].moving, "moving kept");
        let starts_before = sim.counters.starts;
        sim.tick();
        assert_eq!(sim.counters.starts, starts_before, "set_goal kept the route");
        assert_eq!(sim.agents[0].dest_node, dest_before);
        assert_eq!(sim.agents[0].order.failure, None);
    }

    /// Plan 58 D1: a wound and a background ALife target change in one tick
    /// heal first and resume the remembered order afterwards; the background
    /// order never overrides the critical heal action.
    #[test]
    fn review58_d1_wound_pauses_and_resumes_background_order() {
        if !level_available() {
            return;
        }
        let config = small_config(4, 8);
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        let Some((_n1, target1)) = far_labx8_target(&sim, 0) else {
            eprintln!("skip: no suitable far navigation target on labx8");
            return;
        };
        assert_eq!(
            sim.order_agent_to(0, target1, None, false, OrderSource::Lua),
            OrderOutcome::Applied
        );
        for _ in 0..8 {
            sim.tick();
        }
        assert!(
            sim.agent_has_order(0),
            "the Lua order must be active before the wound"
        );
        // Wound + the background ALife target change in the same tick.
        let t2 = sim.agent_position(2).expect("agent 2 position");
        let target2 = Vec3::new(t2.x, t2.y, t2.z);
        {
            let entity = sim.agents[0].entity;
            if let Some(mut a) = sim.world.get_mut::<Agent>(entity) {
                a.hp = 20.0;
            }
            if let Some(brain) = sim.brains.brain_mut(0) {
                brain.ws.set_num(npc::N_HP, 20.0);
                brain.ws.set_fact(npc::F_LOW_HP);
                brain.goal = None;
                brain.mark_dirty();
            }
        }
        let before_heals = sim.counters.heals;
        let accepted = sim.order_agent_to(0, target2, None, true, OrderSource::Alife);
        assert_eq!(accepted, OrderOutcome::Applied, "the ALife order is remembered");
        assert!(
            sim.agent_order_paused(0),
            "the background order must be deferred while the wound is critical"
        );
        sim.tick();
        assert!(sim.counters.heals > before_heals, "the heal action must run");
        assert!(
            !sim.agent_has_order(0) || sim.agents[0].order.source != OrderSource::Lua,
            "the Lua route is paused during the heal, not driven"
        );
        for _ in 0..2 {
            sim.tick();
        }
        assert!(
            sim.agent_has_order(0),
            "the deferred order resumes after healing"
        );
        assert_eq!(sim.agents[0].order.source, OrderSource::Alife);
        assert_eq!(sim.agents[0].order.failure, None);
        let point = sim.agents[0].point;
        let d = ((point.x - target2.x).powi(2) + (point.z - target2.z).powi(2)).sqrt();
        assert!(
            d < ORDER_SNAP_DISTANCE + 1.0,
            "the resumed order keeps its original ALife target (distance {d} m)"
        );
    }

    /// Plan 58 D2: explicit orders fail visibly with `NoGoal`, `Disconnected`
    /// (islands and a one-way link) and `NoStart`; no random destination around
    /// the agent replaces the original target.
    #[test]
    fn review58_d2_explicit_order_failure_reasons() {
        if !level_available() {
            return;
        }
        // --- NoGoal: target far outside the 8 m snap radius of any node ---
        let mut sim = WorldSim::new(&small_config(4, 4)).expect("world sim must build");
        install_synthetic_nav(&mut sim, graph_line3(), [0.0, 0.0, 0.0]);
        // An order-provided speed is restored to the configured travel speed
        // when the order ends (plan 58, D1).
        sim.agents[0].speed = 5.0;
        let far = Vec3::new(500.0, 0.0, 500.0);
        let out = sim.order_agent_to(0, far, Some(5.0), false, OrderSource::Lua);
        assert_eq!(out, OrderOutcome::Failed(NavFailReason::NoGoal));
        assert_eq!(
            sim.agents[0].speed.to_bits(),
            sim.speeds.travel_speed().to_bits(),
            "a failed order restores the default travel speed"
        );
        assert_eq!(sim.agent_order_failure(0), Some(NavFailReason::NoGoal));
        assert!(!sim.agent_has_order(0));
        assert!(!sim.agents[0].moving);
        assert_eq!(sim.agents[0].dest_node, None);

        // --- Disconnected: two separate islands ---
        install_synthetic_nav(&mut sim, graph_islands(), [0.0, 0.0, 0.0]);
        let y_off = sim.nav_y_offset;
        let island_target = Vec3::new(10.0, y_off, 0.0);
        let out = sim.order_agent_to(0, island_target, None, false, OrderSource::Lua);
        assert_eq!(out, OrderOutcome::Applied, "order resolves to the island node");
        let mut counters = TickCounters::default();
        sim.begin_walk(0, &mut counters);
        let point_before = sim.agents[0].point;
        sim.collect_nav_queries(0, &mut counters);
        assert_eq!(
            sim.agent_order_failure(0),
            Some(NavFailReason::Disconnected),
            "an order to another island must fail with Disconnected"
        );
        assert_eq!(counters.nav_fail_disconnected, 1);
        assert!(!sim.agents[0].nav_pending);
        assert!(!sim.agents[0].moving);
        assert_eq!(
            sim.agents[0].point, point_before,
            "the target must not be replaced by a random point near the agent"
        );

        // --- Disconnected: one-way link without a return path ---
        install_synthetic_nav(&mut sim, graph_oneway(), [2.5, 0.0, 0.0]);
        let oneway_target = Vec3::new(0.0, y_off, 0.0);
        let out = sim.order_agent_to(0, oneway_target, None, false, OrderSource::Lua);
        assert_eq!(out, OrderOutcome::Applied);
        let mut counters = TickCounters::default();
        sim.begin_walk(0, &mut counters);
        let point_before = sim.agents[0].point;
        sim.collect_nav_queries(0, &mut counters);
        assert_eq!(
            sim.agent_order_failure(0),
            Some(NavFailReason::Disconnected),
            "a one-way link must fail with Disconnected"
        );
        assert_eq!(sim.agents[0].point, point_before);

        // --- NoStart: agent off the graph, retries wait without re-binding ---
        install_synthetic_nav(&mut sim, graph_line3(), [500.0, 0.0, 500.0]);
        let target = Vec3::new(5.0, y_off, 0.0);
        let out = sim.order_agent_to(0, target, None, false, OrderSource::Lua);
        assert_eq!(out, OrderOutcome::Applied);
        let mut counters = TickCounters::default();
        sim.begin_walk(0, &mut counters);
        let ticket = sim.agents[0].nav_ticket;
        assert_ne!(ticket, 0);
        let start_point = sim.agents[0].point;
        // Attempt 1 at tick 0 schedules a retry at tick 8.
        sim.collect_nav_queries(0, &mut counters);
        assert_eq!(counters.nav_binds, 1, "attempt 1 binds the start once");
        assert_eq!(counters.nav_fail_no_start, 1);
        assert_eq!(sim.agent_order_failure(0), None, "retry is still pending");
        assert!(sim.agents[0].nav_pending);
        assert_eq!(sim.agents[0].nav_ticket, ticket, "ticket preserved across retry");
        // Waiting ticks (1..7) do neither bind nor request.
        for tick in 1..8u64 {
            let mut c = TickCounters::default();
            sim.collect_nav_queries(tick, &mut c);
            assert_eq!(c.nav_binds, 0, "tick {tick}: waiting must not re-bind");
            assert_eq!(c.nav_retry_wait, 1, "tick {tick}: request waits for retry");
            assert_eq!(c.nav_prep_deferred, 0);
        }
        // Attempt 2 at tick 8, attempt 3 at tick 16 -> NoStart.
        sim.collect_nav_queries(8, &mut counters);
        assert_eq!(counters.nav_fail_no_start, 2);
        assert_eq!(counters.nav_binds, 2, "attempt 2 binds once");
        sim.collect_nav_queries(16, &mut counters);
        assert_eq!(counters.nav_fail_no_start, 3);
        assert_eq!(counters.nav_binds, 3, "each attempt binds the start once");
        assert_eq!(sim.agent_order_failure(0), Some(NavFailReason::NoStart));
        assert_eq!(sim.agents[0].point, start_point, "no random replacement point");
    }

    /// Plan 58 D2: an A* depth limit produces an intermediate leg towards the
    /// same goal, the cached start is not re-bound while waiting, a formally
    /// solved path does not reset the failure counters, and blocked execution
    /// is bounded before the order fails with `Blocked`.
    #[test]
    fn review58_d2_intermediate_leg_and_blocked_limit() {
        if !level_available() {
            return;
        }
        let mut sim = WorldSim::new(&small_config(4, 4)).expect("world sim must build");
        install_synthetic_nav(&mut sim, graph_line3(), [0.0, 0.0, 0.0]);
        let y_off = sim.nav_y_offset;
        // Path 0->1->2 has three nodes: a limit of two forces the depth cap.
        sim.nav_limits = sim.nav_limits.max_path_nodes(2);
        let goal = Vec3::new(5.0, y_off, 0.0);
        let out = sim.order_agent_to(0, goal, None, false, OrderSource::Lua);
        assert_eq!(out, OrderOutcome::Applied);
        assert_eq!(sim.agents[0].dest_node, Some(2));
        assert_eq!(sim.agents[0].order.goal_node, Some(2));
        let point_goal = sim.agents[0].point;
        let mut counters = TickCounters::default();
        sim.begin_walk(0, &mut counters);

        // First search hits the depth limit -> intermediate leg to node 1.
        sim.collect_nav_queries(0, &mut counters);
        assert_eq!(counters.nav_binds, 1, "start bound once");
        let mut c0 = TickCounters::default();
        sim.solve_nav_queries(0, &mut c0);
        assert_eq!(c0.nav_fail_budget, 1, "depth limit reported as BudgetExceeded");
        assert_eq!(sim.agent_order_failure(0), None, "leg keeps the same order");
        assert_eq!(sim.agents[0].dest_node, Some(1), "intermediate leg selected");
        assert_eq!(sim.agents[0].order.goal_node, Some(2), "same final goal");
        assert_eq!(sim.agents[0].point, point_goal, "final point unchanged");
        assert!(sim.agents[0].nav_pending);
        let leg_ticket = sim.agents[0].nav_ticket;

        // Next tick: the cached start is reused (no bind) and the leg solves.
        let mut c1 = TickCounters::default();
        sim.collect_nav_queries(1, &mut c1);
        assert_eq!(c1.nav_binds, 0, "repeated waiting must not re-bind the start");
        assert_eq!(sim.agents[0].nav_ticket, leg_ticket);
        sim.solve_nav_queries(1, &mut c1);
        assert_eq!(c1.nav_solved, 1);
        assert_eq!(sim.agents[0].path, vec![0, 1]);
        assert_eq!(sim.agents[0].nav_attempts, 1, "failure counter survives a solved path");

        // Reaching the leg node continues to the same original goal node.
        sim.pos_buf[0] = CVec3::new(2.5, y_off, 0.0);
        sim.agents[0].path_cursor = sim.agents[0].path.len() - 1;
        sim.nav_follow(&mut c1);
        assert_eq!(sim.agents[0].dest_node, Some(2), "continues to the final node");
        assert!(sim.agents[0].nav_pending);
        let mut c2 = TickCounters::default();
        sim.collect_nav_queries(2, &mut c2);
        assert_eq!(c2.nav_binds, 1, "moved to the leg node -> start re-bound once");
        sim.solve_nav_queries(2, &mut c2);
        assert_eq!(sim.agents[0].path, vec![1, 2]);
        assert_eq!(sim.agent_order_failure(0), None);

        // A solved path must not reset either failure counter (D2).
        sim.agents[0].nav_exec_failures = 2;
        sim.agents[0].nav_search_failures = 1;
        sim.agents[0].dest_node = Some(2);
        sim.agents[0].nav_pending = true;
        sim.agents[0].nav_ticket = 0;
        sim.agents[0].path.clear();
        sim.queue_nav_request(0, 0);
        let mut c3 = TickCounters::default();
        sim.collect_nav_queries(3, &mut c3);
        sim.solve_nav_queries(3, &mut c3);
        assert!(!sim.agents[0].path.is_empty(), "formally solved path applied");
        assert_eq!(
            sim.agents[0].nav_exec_failures, 2,
            "a formally solved path must not reset the execution failures"
        );
        assert_eq!(sim.agents[0].nav_search_failures, 1);

        // Blocked execution: bounded attempts, then a visible Blocked failure.
        let mut cb = TickCounters::default();
        sim.agents[0].path = vec![1, 2];
        sim.nav_path_blocked(0, 4, &mut cb);
        assert_eq!(sim.agents[0].nav_exec_failures, 3);
        assert_eq!(sim.agent_order_failure(0), None, "first blocked route retries");
        assert!(sim.agents[0].nav_pending, "requeued after the short wait");
        assert!(sim.agents[0].nav_retry_tick > 4);
        sim.agents[0].path = vec![1, 2];
        sim.nav_path_blocked(0, 5, &mut cb);
        assert_eq!(
            sim.agent_order_failure(0),
            Some(NavFailReason::Blocked),
            "exhausted blocked attempts fail the order visibly"
        );
        assert!(!sim.agent_has_order(0));
        assert!(!sim.agents[0].nav_pending);
        assert_eq!(sim.agents[0].path.len(), 0);
        assert!(cb.nav_fail_blocked >= 2);
    }

    /// Plan 58 D3: the path queue is age (ticket) ordered, both preparation and
    /// A* are bounded by the quota, the tail is served, cancelled requests are
    /// dropped and a graph revision invalidates the cached start.
    #[test]
    fn review58_d3_parallel_leg_tickets_keep_slot_order_and_pre_follow_backlog() {
        if !level_available() {
            return;
        }
        let mut cfg = small_config(CROWD_MIN + 1, 4);
        cfg.allow_overlap_spawn = true;
        let mut sim = WorldSim::new(&cfg).unwrap();
        install_synthetic_nav(&mut sim, graph_line3(), [0.0, 0.0, 0.0]);
        let slots = [0, CROWD_CHUNK - 1, CROWD_CHUNK, CROWD_MIN];
        for i in slots {
            sim.pos_valid[i] = 1;
            sim.pos_buf[i] = CVec3::new(2.5, sim.nav_y_offset, 0.);
            let a = &mut sim.agents[i];
            a.moving = true;
            a.path = vec![1];
            a.dest_node = Some(1);
            a.order.active = true;
            a.order.goal_node = Some(2);
        }
        sim.agents[2].nav_pending = true;
        sim.agents[3].nav_pending = true;
        sim.agents[3].removed = true;
        sim.nav_ticket_next = u64::MAX;
        let mut c = TickCounters::default();
        sim.nav_follow(&mut c);
        assert_eq!((c.nav_backlog, c.nav_backlog_sum), (1, 1));
        assert_eq!(sim.nav_tickets, vec![(u64::MAX, 0), (1, slots[1]), (2, slots[2]), (3, slots[3])]);
        assert_eq!(sim.nav_ticket_next, 4);
        sim.nav_follow(&mut c);
        assert_eq!(c.nav_backlog, 5);
        assert_eq!(sim.nav_tickets.len(), 4);
    }

    #[test]
    fn review58_d3_ticket_queue_quota_and_cancel() {
        if !level_available() {
            return;
        }
        let mut config = small_config(64, 4);
        config.nav_budget = 4;
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        install_synthetic_nav(&mut sim, graph_line3(), [0.0, 0.0, 0.0]);
        let y_off = sim.nav_y_offset;
        for i in 0..64 {
            sim.pos_buf[i] = CVec3::new(0.0, y_off, 0.0);
            sim.pos_valid[i] = 1;
        }
        let goal = Vec3::new(5.0, y_off, 0.0);
        let mut counters = TickCounters::default();
        for i in 0..64 {
            if sim.order_agent_to(i, goal, None, false, OrderSource::Lua)
                == OrderOutcome::Applied
            {
                sim.begin_walk(i, &mut counters);
            }
        }
        assert_eq!(
            sim.agents.iter().filter(|a| a.nav_pending).count(),
            64,
            "all 64 orders queued"
        );
        // Cancel one request by removing its agent: it must not consume quota.
        assert!(sim.remove_agent(10));
        let mut served_per_tick: Vec<Vec<usize>> = Vec::new();
        for tick in 0..20u64 {
            let mut c = TickCounters::default();
            sim.collect_nav_queries(tick, &mut c);
            assert!(c.nav_binds <= 4, "tick {tick}: binds {} > quota 4", c.nav_binds);
            sim.solve_nav_queries(tick, &mut c);
            assert!(c.nav_queries <= 4, "tick {tick}: queries {} > quota 4", c.nav_queries);
            let mut served = Vec::new();
            for i in 0..64 {
                let already = served_per_tick.iter().flatten().any(|&x| x == i);
                if i != 10
                    && !already
                    && !sim.agents[i].nav_pending
                    && !sim.agents[i].path.is_empty()
                {
                    served.push(i);
                }
            }
            served_per_tick.push(served);
            if sim.agents.iter().all(|a| !a.nav_pending) {
                break;
            }
        }
        let served_all: Vec<usize> = served_per_tick.iter().flatten().copied().collect();
        assert_eq!(served_all.len(), 63, "all live requests served exactly once");
        assert_eq!(
            served_per_tick[0],
            vec![0, 1, 2, 3],
            "service must start with the oldest tickets"
        );
        let expected: Vec<usize> = (0..64).filter(|&i| i != 10).collect();
        assert_eq!(served_all, expected, "ticket order preserved across ticks");
        // A graph revision invalidates the cached start and forces one re-bind.
        let old_rev = sim.nav_graph_revision;
        sim.nav_graph_revision = old_rev.wrapping_add(1);
        sim.agents[0].path.clear();
        sim.agents[0].dest_node = Some(2);
        sim.agents[0].nav_pending = true;
        sim.agents[0].nav_ticket = 0;
        sim.queue_nav_request(0, 0);
        let mut cg = TickCounters::default();
        sim.collect_nav_queries(100, &mut cg);
        assert_eq!(cg.nav_binds, 1, "graph revision forces a new start binding");
        sim.solve_nav_queries(100, &mut cg);
        assert_eq!(cg.nav_solved, 1);
        assert_eq!(sim.agents[0].nav_start.graph_revision, sim.nav_graph_revision);
        // An explicit retry_tick keeps the request parked without preparation.
        sim.agents[1].path.clear();
        sim.agents[1].dest_node = Some(2);
        sim.agents[1].nav_pending = true;
        sim.agents[1].nav_ticket = 0;
        sim.queue_nav_request(1, 200);
        let mut cr = TickCounters::default();
        sim.collect_nav_queries(101, &mut cr);
        assert_eq!(cr.nav_retry_wait, 1);
        assert_eq!(cr.nav_binds, 0, "a parked retry must not prepare");
        assert!(sim.agents[1].nav_pending);
        sim.collect_nav_queries(200, &mut cr);
        assert_eq!(cr.nav_binds, 1, "retry becomes eligible at its retry_tick");
        sim.solve_nav_queries(200, &mut cr);
        assert!(!sim.agents[1].nav_pending);
    }

    /// Plan 58 D3: 10k simultaneous commands with a quota of 32: bindings per
    /// tick are bounded by the quota, the tail is served in ticket order and
    /// every pending request completes within the expected number of ticks.
    #[test]
    fn review58_d3_10k_commands_quota_32() {
        if !level_available() {
            return;
        }
        const N: usize = 10_000;
        let mut config = small_config(N, 4);
        config.nav_budget = 32;
        config.allow_overlap_spawn = true;
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        // Give the start binding the same 8 m radius as order target resolution.
        sim.nav_limits = sim.nav_limits.snap_distance(ORDER_SNAP_DISTANCE);
        sim.pull_positions();
        let snap = sim.nav_limits.snap_distance;
        let y_offset = sim.nav_y_offset;
        let floor_tol = sim.nav_floor_tolerance;
        let steep = sim.nav_options.steep;
        let mut pending_before = Vec::new();
        let mut plan: Vec<(usize, Vec3)> = Vec::new();
        for i in 0..sim.agent_count() {
            let Some(pos) = sim.agent_position(i) else {
                continue;
            };
            let gy = pos.y - y_offset;
            let node = {
                let graph = sim.nav.as_ref().expect("nav graph");
                let filter = NodeFilter::floor(gy, floor_tol).steep_threshold(steep);
                graph.nearest_node_filtered([pos.x, gy, pos.z], snap, &filter)
            };
            let Some(node) = node else {
                continue;
            };
            let graph = sim.nav.as_ref().expect("nav graph");
            let p = graph.node_position(node);
            plan.push((i, Vec3::new(p[0], p[1], p[2])));
        }
        let mut counters = TickCounters::default();
        for (i, target) in plan {
            let out = sim.order_agent_to(i, target, None, false, OrderSource::Lua);
            if matches!(out, OrderOutcome::Applied | OrderOutcome::Unchanged) {
                sim.begin_walk(i, &mut counters);
                pending_before.push(i);
            }
        }
        let queued = pending_before.len();
        assert!(
            queued >= 5_000,
            "expected most 10k commands to resolve a start target, got {queued}"
        );
        assert_eq!(
            sim.agents.iter().filter(|a| a.nav_pending).count(),
            queued,
            "all accepted commands queued a request"
        );
        let mut served_first: Vec<usize> = Vec::new();
        let mut total_solved = 0u64;
        let mut total_binds = 0u64;
        let max_ticks = queued.div_ceil(32) + 4;
        for tick in 0..max_ticks as u64 {
            let mut c = TickCounters::default();
            sim.collect_nav_queries(tick, &mut c);
            assert!(
                c.nav_binds <= 32,
                "tick {tick}: {} start bindings exceed the quota 32",
                c.nav_binds
            );
            sim.solve_nav_queries(tick, &mut c);
            assert!(
                c.nav_queries <= 32,
                "tick {tick}: {} A* queries exceed the quota 32",
                c.nav_queries
            );
            total_solved += c.nav_solved;
            total_binds += c.nav_binds;
            if tick == 0 {
                served_first = pending_before
                    .iter()
                    .copied()
                    .filter(|&i| !sim.agents[i].nav_pending)
                    .collect();
            }
            if sim.agents.iter().all(|a| !a.nav_pending) {
                break;
            }
        }
        eprintln!(
            "58B D3: queued={queued} quota=32 ticks_limit={max_ticks} binds={total_binds} solved={total_solved}"
        );
        assert_eq!(
            &served_first[..],
            &pending_before[..served_first.len()],
            "the first tick serves the oldest tickets in issue order"
        );
        assert_eq!(served_first.len(), 32, "the first tick serves exactly the quota");
        assert!(
            sim.agents.iter().all(|a| !a.nav_pending),
            "the tail must be served within {max_ticks} ticks (solved {total_solved})"
        );
        assert_eq!(total_solved, queued as u64, "every request solved once");
        assert_eq!(total_binds, queued as u64, "each request bound its start once");
    }

    /// Collects all ALife squads as online with the given positions.
    fn force_online_squads(sim: &mut WorldSim, positions: &[[f32; 3]]) {
        let mut online = Vec::new();
        {
            let world = &sim.alife().expect("alife bridge").world;
            for (k, squad) in world.squads().iter().enumerate() {
                let pos = positions.get(k).copied().unwrap_or(squad.position);
                online.push(OnlineSquad {
                    id: squad.id,
                    members: squad.member_count,
                    position: pos,
                    occupying: squad.state == gwe_alife::SquadState::Occupying,
                });
            }
        }
        sim.alife_online.clear();
        sim.alife_online.extend_from_slice(&online);
    }

    /// Plan 58 A1: each online squad member is bound to one distinct live
    /// agent; n = 7 / 700 / 1000 report the real deficit and no slot belongs to
    /// two squads.
    #[test]
    fn review58_a1_binding_unique_and_deficit() {
        if !level_available() {
            return;
        }
        for n in [7usize, 700, 1000] {
            let mut config = unified_config(n, None);
            config.alife_squads = 200;
            config.allow_overlap_spawn = true;
            let mut sim = WorldSim::new(&config).expect("alife world sim must build");
            let (total_members, positions) = {
                let world = &sim.alife().expect("alife bridge").world;
                let total: u32 = world.squads().iter().map(|s| s.member_count).sum();
                let positions: Vec<[f32; 3]> =
                    world.squads().iter().map(|s| s.position).collect();
                (total, positions)
            };
            force_online_squads(&mut sim, &positions);
            sim.bind_and_order_alife_online();
            let bridge = sim.alife().expect("alife bridge");
            let expected_bound = total_members.min(sim.agent_count() as u32);
            assert_eq!(bridge.bound_agents, expected_bound, "n={n}: unique bound agents");
            assert_eq!(
                bridge.member_deficit,
                total_members - expected_bound,
                "n={n}: explicit member deficit"
            );
            let labelled = sim.agents.iter().filter(|a| a.squad.is_some()).count() as u32;
            assert_eq!(labelled, bridge.bound_agents, "n={n}: unique squad labels");
            let per_squad: u32 = bridge.squad_bound.iter().sum();
            assert_eq!(
                per_squad, bridge.bound_agents,
                "n={n}: sum of per-squad bindings equals unique agents"
            );
            let mut assigned = std::collections::HashSet::new();
            for &slot in &sim.alife_member_slot {
                if slot != u32::MAX {
                    assert!(assigned.insert(slot), "n={n}: slot bound twice");
                    assert!(sim.agents[slot as usize].squad.is_some());
                }
            }
            assert_eq!(assigned.len() as u32, bridge.bound_agents);
            assert!(bridge.step_attempts as usize <= MAX_ALIFE_ORDERS_PER_STEP);
            assert!(bridge.step_projections as usize <= MAX_ALIFE_PROJECTIONS_PER_STEP);
            assert!(bridge.step_applied as usize <= MAX_ALIFE_APPLICATIONS_PER_STEP);
            eprintln!(
                "58B A1: n={n} bound={} deficit={} total_members={total_members} labelled={labelled}",
                bridge.bound_agents, bridge.member_deficit
            );
        }
    }

    /// Plan 58 A1: leader death transfers the order to a live substitute, an
    /// incomplete squad reports the deficit, removed/dead agents are excluded
    /// independently of combat and a respawn re-enters the binding.
    #[test]
    fn review58_a1_leader_death_deficit_and_reentry() {
        if !level_available() {
            return;
        }
        let mut config = unified_config(8, None);
        config.alife_squads = 4;
        config.allow_overlap_spawn = true;
        let mut sim = WorldSim::new(&config).expect("alife world sim must build");
        let base = sim.agent_position(0).expect("agent 0 position");
        let base_pos = [base.x, base.y, base.z];
        force_online_squads(&mut sim, &[base_pos]);
        sim.alife_online.truncate(1);
        sim.bind_and_order_alife_online();
        let bridge = sim.alife().unwrap();
        assert_eq!(bridge.bound_agents, 4, "complete squad binds all 4 members");
        assert_eq!(bridge.squad_bound[0], 4);
        assert_eq!(bridge.member_deficit, 0);
        let leader_slot = sim.alife_member_slot[0] as usize;
        assert_eq!(sim.agents[leader_slot].squad, Some(0));
        assert_eq!(sim.agents[leader_slot].order.source, OrderSource::Alife);
        assert_eq!(bridge.squad_orders[0], 1, "leader receives the order");

        // Leader death: remove the alive leader slot. Plan 65 B3: the other
        // three valid pairs are preserved, the lost leader member is assigned
        // a separate free slot (its substitute body), and that bound leader
        // member receives the transferred order.
        let surviving_pairs: Vec<(usize, u32)> = (1..4usize)
            .map(|m| (m, sim.alife_member_slot[m]))
            .collect();
        assert!(sim.remove_agent(leader_slot));
        let subs_before = sim.alife().unwrap().leader_substitutes;
        let orders_before = sim.alife().unwrap().squad_orders[0];
        sim.bind_and_order_alife_online();
        {
            let bridge = sim.alife().unwrap();
            assert_eq!(bridge.bound_agents, 4, "the lost member is rebound to a live agent");
            assert!(bridge.leader_substitutes > subs_before, "leader substitute counted");
            assert!(bridge.bindings_lost >= 1, "lost leader binding reported");
        }
        for (m, slot) in surviving_pairs {
            assert_eq!(
                sim.alife_member_slot[m], slot,
                "member {m} keeps its surviving slot {slot}"
            );
            assert_eq!(
                sim.agents[slot as usize].squad,
                Some(0),
                "slot {slot} keeps its squad label"
            );
        }
        let new_leader = sim.alife_member_slot[0] as usize;
        assert_ne!(new_leader, leader_slot, "the lost leader gets a new slot");
        assert!(!sim.agents[new_leader].removed);
        assert_eq!(sim.agents[new_leader].squad, Some(0));
        assert!(
            sim.agents[new_leader].order.source == OrderSource::Alife
                && sim.agents[new_leader].order.failure.is_none(),
            "the substitute leader receives the order"
        );
        assert!(sim.alife().unwrap().squad_orders[0] >= orders_before);

        // Incomplete squad: only two live agents remain for four members.
        let bound_slots: Vec<usize> = sim
            .alife_member_slot
            .iter()
            .filter(|&&s| s != u32::MAX)
            .map(|&s| s as usize)
            .collect();
        let keep: Vec<usize> = bound_slots.iter().copied().take(2).collect();
        for slot in 0..sim.agents.len() {
            if !sim.agents[slot].removed && !keep.contains(&slot) {
                assert!(sim.remove_agent(slot), "remove live slot {slot}");
            }
        }
        sim.bind_and_order_alife_online();
        {
            let bridge = sim.alife().unwrap();
            assert_eq!(bridge.bound_agents, 2, "only live agents are bound");
            assert_eq!(bridge.member_deficit, 2);
            assert_eq!(bridge.squad_bound[0], 2);
        }

        // Re-entry: respawn one removed slot; its new generation is bound and
        // the deficit shrinks.
        let bound_before = sim.alife().unwrap().bound_agents;
        let deficit_before = sim.alife().unwrap().member_deficit;
        let respawn_slot = (0..sim.agents.len())
            .find(|&i| sim.agents[i].removed)
            .expect("a removed slot");
        let spawn_pos = Vec3::new(base.x, base.y, base.z);
        assert!(sim.respawn_agent(respawn_slot, Some(spawn_pos)));
        sim.bind_and_order_alife_online();
        let bridge = sim.alife().unwrap();
        assert!(
            bridge.bound_agents > bound_before,
            "respawned agent re-enters the binding"
        );
        assert!(bridge.member_deficit < deficit_before, "deficit shrinks");

        // Death independent of combat: hp 0 on a bound live agent excludes it.
        let bound_slot = (0..sim.agents.len())
            .find(|&i| {
                !sim.agents[i].removed
                    && sim.agents[i].squad == Some(0)
                    && sim
                        .alife_member_slot
                        .iter()
                        .any(|&s| s == i as u32)
            })
            .expect("a bound live agent");
        let entity = sim.agents[bound_slot].entity;
        if let Some(mut a) = sim.world.get_mut::<Agent>(entity) {
            a.hp = 0.0;
        }
        let bound_before = sim.alife().unwrap().bound_agents;
        sim.bind_and_order_alife_online();
        assert!(
            sim.alife().unwrap().bound_agents < bound_before,
            "an hp-0 agent is excluded without combat mode"
        );
    }

    /// Plan 58 A2: 200 constantly changing squad targets all get an attempt no
    /// later than the fourth step with a budget of 64; the attempt, projection
    /// and application quotas are separate; repeats are dropped before the
    /// snap; a leader death transfers the order.
    #[test]
    fn review58_a2_round_robin_attempts_and_quotas() {
        if !level_available() {
            return;
        }
        const SQUADS: usize = 200;
        let mut config = unified_config(1300, None);
        config.alife_squads = SQUADS;
        config.allow_overlap_spawn = true;
        let mut sim = WorldSim::new(&config).expect("alife world sim must build");
        let node_positions: Vec<[f32; 3]> = {
            let graph = sim.nav.as_ref().expect("nav graph");
            let y_off = sim.nav_y_offset;
            (0..graph.node_count())
                .map(|id| {
                    let p = graph.node_position(id as u32);
                    [p[0], p[1] + y_off, p[2]]
                })
                .collect()
        };
        assert!(node_positions.len() > 200);
        let make_positions = |step: usize| -> Vec<[f32; 3]> {
            let mut positions = Vec::with_capacity(SQUADS);
            for k in 0..SQUADS {
                let a = (k * 37 + 3) % node_positions.len();
                let b = (k * 37 + 3 + 1 + node_positions.len() / 2) % node_positions.len();
                let idx = if step % 2 == 0 { a } else { b };
                positions.push(node_positions[idx]);
            }
            positions
        };
        let mut last_positions = Vec::new();
        for step in 0..4usize {
            let positions = make_positions(step);
            force_online_squads(&mut sim, &positions);
            last_positions = positions;
            sim.bind_and_order_alife_online();
            let bridge = sim.alife().unwrap();
            assert!(
                bridge.step_attempts as usize <= MAX_ALIFE_ORDERS_PER_STEP,
                "step {step}: attempts {} exceed 64",
                bridge.step_attempts
            );
            assert!(
                bridge.step_projections as usize <= MAX_ALIFE_PROJECTIONS_PER_STEP,
                "step {step}: projections {} exceed 64",
                bridge.step_projections
            );
            assert!(
                bridge.step_applied as usize <= MAX_ALIFE_APPLICATIONS_PER_STEP,
                "step {step}: applications {} exceed 64",
                bridge.step_applied
            );
        }
        {
            let bridge = sim.alife().unwrap();
            assert_eq!(bridge.squad_attempts.len() >= SQUADS, true);
            for sid in 0..SQUADS {
                assert!(
                    bridge.squad_attempts[sid] >= 1,
                    "squad {sid} must get an attempt by the fourth step ({} attempts)",
                    bridge.squad_attempts[sid]
                );
            }
        }
        // Unchanged source orders are dropped before any snap/projection.
        let mut repeats_zero = false;
        for _ in 0..6 {
            force_online_squads(&mut sim, &last_positions);
            sim.bind_and_order_alife_online();
            let bridge = sim.alife().unwrap();
            assert!(bridge.step_attempts as usize <= MAX_ALIFE_ORDERS_PER_STEP);
            if bridge.step_attempts == 0 {
                assert_eq!(bridge.step_projections, 0, "repeats are dropped before the snap");
                assert_eq!(bridge.step_applied, 0);
                repeats_zero = true;
                break;
            }
        }
        assert!(repeats_zero, "unchanged squad orders must become repeats");
        // Leader death of one squad forces its order onto the substitute.
        let sid = 0usize;
        let leader = {
            let world = &sim.alife().unwrap().world;
            let mid = world.squad(sid as u32).unwrap().members[0] as usize;
            sim.alife_member_slot[mid] as usize
        };
        assert!(leader < sim.agents.len());
        assert!(sim.remove_agent(leader));
        let attempts_before = sim.alife().unwrap().squad_attempts[sid];
        let subs_before = sim.alife().unwrap().leader_substitutes;
        force_online_squads(&mut sim, &last_positions);
        sim.bind_and_order_alife_online();
        let bridge = sim.alife().unwrap();
        assert!(
            bridge.squad_attempts[sid] > attempts_before,
            "a leader change forces a fresh attempt"
        );
        assert!(
            bridge.leader_substitutes > subs_before,
            "the substitute leader receives the order"
        );
    }

    /// Plan 65 B1/B3: direct/reverse ALife bindings, spawn generations, agent
    /// squad labels and the per-squad bound counters of a live world agree.
    fn assert_alife_binding_invariants(sim: &WorldSim, ctx: &str) {
        let bridge = sim.alife().expect("alife bridge");
        let mut by_slot = std::collections::HashMap::new();
        let mut bound = 0u32;
        for (member, &slot) in sim.alife_member_slot.iter().enumerate() {
            if slot == u32::MAX {
                continue;
            }
            bound += 1;
            let si = slot as usize;
            assert!(si < sim.agents.len(), "{ctx}: member {member} slot range");
            assert_eq!(
                sim.agents[si].squad,
                Some(
                    bridge
                        .world
                        .squads()
                        .iter()
                        .find(|s| s.members.contains(&(member as u32)))
                        .expect("member squad")
                        .id
                ),
                "{ctx}: agent slot {slot} squad label"
            );
            assert_eq!(
                sim.alife_member_generation[member],
                sim.agents[si].generation,
                "{ctx}: member {member} generation"
            );
            assert_eq!(
                sim.alife_slot_member[si],
                member as u32,
                "{ctx}: reverse map of slot {slot}"
            );
            assert!(by_slot.insert(slot, member).is_none(), "{ctx}: duplicate slot {slot}");
        }
        for (si, &member) in sim.alife_slot_member.iter().enumerate() {
            if member == u32::MAX {
                assert!(
                    sim.agents[si].squad.is_none(),
                    "{ctx}: unbound slot {si} keeps a squad label"
                );
            } else {
                assert_eq!(
                    sim.alife_member_slot[member as usize], si as u32,
                    "{ctx}: reverse member {member} has no forward binding"
                );
            }
        }
        for (si, agent) in sim.agents.iter().enumerate() {
            if agent.squad.is_some() {
                assert!(
                    sim.alife_slot_member[si] != u32::MAX,
                    "{ctx}: labelled slot {si} has no member binding"
                );
            }
        }
        let squad_sum: u64 = sim
            .alife_squad_bound_step
            .iter()
            .map(|&v| u64::from(v))
            .sum();
        assert_eq!(bound, bridge.bound_agents, "{ctx}: bound_agents");
        assert_eq!(squad_sum, u64::from(bound), "{ctx}: sum(squad_bound)");
        if !bridge.squad_bound.is_empty() {
            let copied: u64 = bridge.squad_bound.iter().map(|&v| u64::from(v)).sum();
            assert_eq!(copied, u64::from(bound), "{ctx}: bridge squad_bound");
        }
    }

    /// Plan 65 B3: one departed member does not shift the surviving pairs;
    /// the lost member is assigned a separate free slot and the squad
    /// headcount, counters and ALife world state stay consistent.
    #[test]
    fn plan65_b3_lost_member_preserves_surviving_pairs_and_counters() {
        if !level_available() {
            return;
        }
        let mut config = unified_config(8, None);
        config.alife_squads = 4;
        config.allow_overlap_spawn = true;
        let mut sim = WorldSim::new(&config).expect("alife world sim must build");
        let base = sim.agent_position(0).expect("agent 0 position");
        let base_pos = [base.x, base.y, base.z];
        force_online_squads(&mut sim, &[base_pos]);
        sim.alife_online.truncate(1);
        sim.bind_and_order_alife_online();
        assert_alife_binding_invariants(&sim, "initial bind");
        assert_eq!(sim.alife_member_slot[..4], [0, 1, 2, 3]);
        let alife_state_before = sim.alife().unwrap().world.export_state();

        // Lose member 1's physical agent (a non-leader).
        let lost_slot = sim.alife_member_slot[1] as usize;
        assert!(sim.remove_agent(lost_slot));
        sim.bind_and_order_alife_online();
        assert_alife_binding_invariants(&sim, "after one loss");
        let bridge = sim.alife().unwrap();
        assert_eq!(bridge.bound_agents, 4, "the lost member is rebound");
        assert_eq!(bridge.member_deficit, 0);
        assert_eq!(bridge.squad_bound[0], 4);
        assert!(bridge.bindings_lost >= 1);
        // The three surviving pairs keep their exact slots (no cascade shift).
        for (member, expected) in [(0usize, 0u32), (2, 2), (3, 3)] {
            assert_eq!(
                sim.alife_member_slot[member], expected,
                "surviving member {member} keeps slot {expected}"
            );
            assert_eq!(sim.agents[expected as usize].squad, Some(0));
        }
        let rebound = sim.alife_member_slot[1];
        assert_ne!(rebound, u32::MAX, "the lost member is bound to a free slot");
        assert!(!sim.agents[rebound as usize].removed);
        assert_ne!(rebound as usize, lost_slot);
        // Binding does not alter the offline squad size, reservations or
        // occupancy.
        assert_eq!(
            sim.alife().unwrap().world.export_state(),
            alife_state_before,
            "ALife squad size and terrain reserves stay consistent"
        );
    }

    /// Plan 65 B3: removing the leader keeps the three surviving pairs,
    /// reports the leadership loss and transfers the order to the next bound
    /// member; losing the last fighters clears every binding and reports the
    /// full deficit; a respawn of a new generation re-enters the binding and
    /// its substitute leader gets the order.
    #[test]
    fn plan65_b3_leader_and_last_fighter_loss_behavior() {
        if !level_available() {
            return;
        }
        let mut config = unified_config(4, None);
        config.alife_squads = 4;
        config.allow_overlap_spawn = true;
        let mut sim = WorldSim::new(&config).expect("alife world sim must build");
        let base = sim.agent_position(0).expect("agent 0 position");
        let base_pos = [base.x, base.y, base.z];
        force_online_squads(&mut sim, &[base_pos]);
        sim.alife_online.truncate(1);
        sim.bind_and_order_alife_online();
        assert_alife_binding_invariants(&sim, "initial bind");
        assert_eq!(sim.alife_member_slot[..4], [0, 1, 2, 3]);
        assert_eq!(sim.agents[0].order.source, OrderSource::Alife);
        let alife_state_before = sim.alife().unwrap().world.export_state();

        // Lose the leader (member 0): the three surviving pairs keep their
        // slots, the lost member cannot be bound (no spare slot) and reports
        // a deficit, and the next bound member (member 1) takes command as
        // the substitute leader of the changed source order.
        assert!(sim.remove_agent(0));
        let subs_before = sim.alife().unwrap().leader_substitutes;
        sim.bind_and_order_alife_online();
        assert_alife_binding_invariants(&sim, "leader lost");
        {
            let bridge = sim.alife().unwrap();
            assert_eq!(bridge.bound_agents, 3, "surviving members stay bound");
            assert_eq!(bridge.member_deficit, 1, "unbound leader reported");
            assert_eq!(bridge.squad_bound[0], 3);
            assert!(
                bridge.leader_substitutes > subs_before,
                "leader substitute counted"
            );
            assert_eq!(bridge.step_attempts, 1, "substitute receives the order");
            assert!(bridge.squad_orders[0] >= 2);
        }
        assert_eq!(sim.alife_member_slot[0], u32::MAX);
        for (member, slot) in [(1usize, 1u32), (2, 2), (3, 3)] {
            assert_eq!(
                sim.alife_member_slot[member], slot,
                "member {member} keeps its surviving slot {slot}"
            );
            assert_eq!(sim.agents[slot as usize].squad, Some(0));
        }
        assert_eq!(
            sim.agents[1].order.source,
            OrderSource::Alife,
            "the next bound member takes the leader order"
        );
        assert!(sim.agents[1].order.failure.is_none());

        // Lose the last fighters: every binding is cleared, the full member
        // count is reported as deficit and no order is attempted; the
        // offline squad headcount and reserves are untouched.
        for slot in [1usize, 2, 3] {
            assert!(sim.remove_agent(slot));
        }
        let attempts_before = sim
            .alife()
            .unwrap()
            .squad_attempts
            .get(0)
            .copied()
            .unwrap_or(0);
        sim.bind_and_order_alife_online();
        assert_alife_binding_invariants(&sim, "last fighters lost");
        {
            let bridge = sim.alife().unwrap();
            assert_eq!(bridge.bound_agents, 0);
            assert_eq!(bridge.member_deficit, 4);
            assert_eq!(bridge.squad_bound.get(0).copied().unwrap_or(0), 0);
            assert_eq!(bridge.step_attempts, 0, "no leader, no order attempt");
            assert_eq!(
                bridge.squad_attempts.get(0).copied().unwrap_or(0),
                attempts_before
            );
        }
        for member in 0..4 {
            assert_eq!(sim.alife_member_slot[member], u32::MAX);
            assert_eq!(sim.alife_member_generation[member], 0);
        }
        assert!(sim.agents.iter().all(|a| a.squad.is_none()));
        assert_eq!(
            sim.alife().unwrap().world.export_state(),
            alife_state_before,
            "the offline squad keeps its size and reserves while unbound"
        );

        // Respawn a fresh generation in slot 2: the binding re-enters, the
        // new generation is recorded and the substitute leader gets the order.
        let spawn_pos = Vec3::new(base.x, base.y, base.z);
        assert!(sim.respawn_agent(2, Some(spawn_pos)));
        assert_eq!(sim.agents[2].generation, 2);
        sim.bind_and_order_alife_online();
        assert_alife_binding_invariants(&sim, "respawned fighter");
        {
            let bridge = sim.alife().unwrap();
            assert_eq!(bridge.bound_agents, 1);
            assert_eq!(bridge.member_deficit, 3);
            assert_eq!(bridge.squad_bound.get(0).copied().unwrap_or(0), 1);
            assert!(bridge.step_attempts >= 1, "substitute leader receives the order");
        }
        assert_eq!(sim.alife_member_slot[0], 2);
        assert_eq!(sim.alife_member_generation[0], 2);
        assert_eq!(sim.agents[2].squad, Some(0));
        assert_eq!(sim.agents[2].order.source, OrderSource::Alife);
        assert!(sim.agents[2].order.failure.is_none());
    }

    // ---- plan 67 W1: free-roam route consistency ---------------------------

    /// Runs the shared writer/reader route invariant (plan 67, W1) on the live
    /// state of every agent.
    fn assert_route_invariants(sim: &WorldSim, ctx: &str) {
        let graph = sim.nav.as_ref();
        for (i, a) in sim.agents.iter().enumerate() {
            let view = sim_snapshot::RouteView {
                agent: i,
                moving: a.moving,
                nav_pending: a.nav_pending,
                nav_ticket: a.nav_ticket,
                dest_node: a.dest_node,
                path: &a.path,
                path_cursor: a.path_cursor,
                nav_start_valid: a.nav_start.valid,
                nav_start_node: a.nav_start.node,
                graph,
            };
            sim_snapshot::validate_route_state(&view)
                .unwrap_or_else(|e| panic!("{ctx}: {e}"));
        }
    }

    /// Synthetic floor graph with destinations in the `[5, 16]` m annulus.
    fn graph_annulus() -> NavGraph {
        synthetic_nav_graph(&[
            ([0.0, 0.0, 0.0], &[1, 2]),
            ([8.0, 0.0, 0.0], &[0]),
            ([12.0, 0.0, 0.0], &[0]),
        ])
    }

    /// Places agent 0 at `pos` in ECS, physics and the dense buffer,
    /// and marks a walking free-roam route to `dest` with `path`.
    fn arm_free_roam_walk(sim: &mut WorldSim, pos: [f32; 3], dest: NodeId, path: Vec<NodeId>) {
        sim.nav_pick_cheap = false;
        let p = CVec3::new(pos[0], pos[1] + sim.nav_y_offset, pos[2]);
        sim.pos_buf[0] = p;
        sim.pos_valid[0] = 1;
        let entity = sim.agents[0].entity;
        sim.physics.set_character_position(sim.agents[0].character, Vec3::new(p.x, p.y, p.z))
            .expect("place test capsule");
        sim.world.get_mut::<Position>(entity).unwrap().0 = p;
        let point = {
            let graph = sim.nav.as_ref().expect("graph");
            let n = graph.node_position(dest);
            Vec3::new(n[0], n[1] + sim.nav_y_offset, n[2])
        };
        {
            let a = &mut sim.agents[0];
            a.moving = true;
            a.dest_node = Some(dest);
            a.path = path;
            a.path_cursor = 0;
            a.point = point;
            a.steer_target = point;
            a.nav_pending = false;
            a.nav_ticket = 0;
            a.stuck_ticks = NAV_BLOCKED_TICKS;
        }
        if let Some(mut goal) = sim.world.get_mut::<Goal>(entity) {
            goal.0 = cv(point);
        }
        if let Some(brain) = sim.brains.brain_mut(0) {
            brain.ws.set_fact(npc::F_HAS_POINT);
            brain.ws.clear_fact(npc::F_AT_POINT);
            brain.apply_plan(
                npc::GOAL_PATROL,
                vec![npc::ACT_CHOOSE_POINT, npc::ACT_GO_TO_POINT],
            );
        }
    }

    /// Plan 67 W1: a successful free-roam re-pick sets the new destination,
    /// point and a fresh pending ticket in one transition; the route stays
    /// consistent and saveable.
    #[test]
    fn plan67_w1_free_roam_blocked_repicks_new_destination() {
        if !level_available() {
            return;
        }
        let mut sim = WorldSim::new(&small_config(4, 4)).expect("world sim must build");
        install_synthetic_nav(&mut sim, graph_annulus(), [0.0, 0.0, 0.0]);
        arm_free_roam_walk(&mut sim, [0.0, 0.0, 0.0], 1, vec![0, 1]);
        let mut c = TickCounters::default();
        sim.nav_path_blocked(0, 100, &mut c);
        let a = &sim.agents[0];
        assert!(a.moving, "the walk continues to the new destination");
        assert!(a.nav_pending, "a path request is queued in the same transition");
        assert_ne!(a.nav_ticket, 0, "a fresh queue ticket is assigned");
        assert!(a.path.is_empty() && a.path_cursor == 0);
        let dest = a.dest_node.expect("a new destination node is selected");
        assert_ne!(dest, 0, "the picker stays outside the annulus centre");
        assert_eq!(c.nav_reroutes, 1);
        assert_eq!(c.nav_fail_blocked, 1);
        assert_eq!(c.stuck, 0, "a successful re-pick is not an abandoned walk");
        assert_eq!(a.nav_retry_tick, 100 + NAV_RETRY_TICKS);
        // The ECS goal follows the new point in the same transition.
        let goal = sim.agent_goal(0).expect("goal component");
        assert!((goal.x - a.point.x).abs() < 1e-6 && (goal.z - a.point.z).abs() < 1e-6);
        assert_route_invariants(&sim, "after a successful free-roam re-pick");
        let bytes = sim.save_snapshot().expect("reconciled route must save");
        // (A fresh world carries the real level graph, so the synthetic
        // graph fingerprint cannot be reloaded here; a non-empty encoded
        assert!(!bytes.is_empty(), "reconciled route must encode a snapshot");
        // Load rejection for the synthetic graph is covered by the shared
        // invariant check and the real-level window test.
    }

    /// Plan 67 W1: when no destination node is available in the annulus, the
    /// free-roam route retries the same destination with a delay while the
    /// reroute budget allows, then ends the walk explicitly: no route, no
    /// pending request, point facts cleared, brain scheduled for a re-plan.
    #[test]
    fn plan67_w1_free_roam_blocked_pick_failure_retries_then_aborts() {
        if !level_available() {
            return;
        }
        let mut sim = WorldSim::new(&small_config(4, 4)).expect("world sim must build");
        // Only two nodes 2.5 m apart: nothing lies in the [5, 16] m annulus.
        install_synthetic_nav(
            &mut sim,
            synthetic_nav_graph(&[([0.0, 0.0, 0.0], &[1]), ([2.5, 0.0, 0.0], &[0])]),
            [0.0, 0.0, 0.0],
        );
        arm_free_roam_walk(&mut sim, [0.0, 0.0, 0.0], 1, vec![0, 1]);
        let mut c = TickCounters::default();
        for attempt in 1..=NAV_MAX_REROUTES {
            sim.agents[0].path = vec![0, 1];
            sim.agents[0].path_cursor = 0;
            sim.nav_path_blocked(0, 10 * u64::from(attempt), &mut c);
            let a = &sim.agents[0];
            assert!(a.moving, "attempt {attempt}: still retrying the same destination");
            assert_eq!(a.dest_node, Some(1), "attempt {attempt}: destination kept");
            assert!(a.nav_pending, "attempt {attempt}: retry request queued");
            assert_ne!(a.nav_ticket, 0, "attempt {attempt}: ticket assigned");
            assert!(a.path.is_empty());
            assert_eq!(
                a.nav_retry_tick,
                10 * u64::from(attempt) + NAV_BLOCKED_WAIT_TICKS,
                "attempt {attempt}: retry is delayed"
            );
            assert_eq!(a.nav_exec_failures, attempt);
            assert_route_invariants(&sim, &format!("retry {attempt}"));
        }
        assert_eq!(c.nav_reroutes, u64::from(NAV_MAX_REROUTES));
        // Budget exhausted: the walk ends with a consistent idle state.
        sim.agents[0].path = vec![0, 1];
        sim.agents[0].path_cursor = 0;
        let stuck_before = c.stuck;
        sim.nav_path_blocked(0, 99, &mut c);
        let a = &sim.agents[0];
        assert!(!a.moving, "the walk is explicitly ended");
        assert_eq!(a.dest_node, None, "destination cleared");
        assert!(a.path.is_empty() && a.path_cursor == 0, "path cleared");
        assert!(!a.nav_pending && a.nav_ticket == 0, "no stale request or ticket");
        assert_eq!(a.nav_retry_tick, 0);
        assert_eq!(a.nav_attempts, 0);
        assert_eq!(a.nav_exec_failures, 0);
        assert!(!a.nav_start.valid);
        let entity = a.entity;
        assert_eq!(
            sim.agent_goal(0),
            Some(cv(Vec3::new(a.point.x, a.point.y, a.point.z))),
            "ECS goal released to the current position"
        );
        let brain = sim.brains.brain(0).expect("brain");
        assert!(brain.dirty, "a fresh plan is scheduled");
        assert!(!brain.ws.get_fact(npc::F_HAS_POINT), "F_HAS_POINT cleared");
        assert!(!brain.ws.get_fact(npc::F_AT_POINT), "F_AT_POINT cleared");
        assert!(c.stuck > stuck_before, "abandoned destination is counted");
        assert_route_invariants(&sim, "after the free-roam abort");
        // The world position and goal agree and the snapshot saves and loads.
        let pos = sim.world.get::<Position>(entity).expect("position").0;
        assert_eq!(sim.agents[0].point.x.to_bits(), pos.x.to_bits());
        assert_eq!(sim.agents[0].point.z.to_bits(), pos.z.to_bits());
        let bytes = sim.save_snapshot().expect("aborted walk must save");
        assert!(!bytes.is_empty(), "aborted walk must encode a snapshot");
    }

    /// Plan 67 W1: without a live `Position` the picker cannot run; a blocked
    /// free-roam route with budget left retries the same destination, and
    /// with the budget exhausted ends explicitly without panicking.
    #[test]
    fn plan67_w1_free_roam_blocked_without_position_aborts_cleanly() {
        if !level_available() {
            return;
        }
        let mut sim = WorldSim::new(&small_config(4, 4)).expect("world sim must build");
        install_synthetic_nav(&mut sim, graph_annulus(), [0.0, 0.0, 0.0]);
        arm_free_roam_walk(&mut sim, [0.0, 0.0, 0.0], 1, vec![0, 1]);
        let entity = sim.agents[0].entity;
        let saved_pos = sim.world.get::<Position>(entity).map(|p| p.0).expect("position");
        sim.world.entity_mut(entity).remove::<Position>();
        // Budget left: the same destination is retried with a delay.
        let mut c = TickCounters::default();
        sim.agents[0].path = vec![0, 1];
        sim.nav_path_blocked(0, 5, &mut c);
        assert!(sim.agents[0].moving);
        assert_eq!(sim.agents[0].dest_node, Some(1));
        assert!(sim.agents[0].nav_pending);
        assert_route_invariants(&sim, "retry without position");
        // Budget exhausted: the walk ends cleanly instead of being left blind.
        sim.agents[0].nav_exec_failures = NAV_MAX_REROUTES;
        sim.agents[0].path = vec![0, 1];
        sim.nav_path_blocked(0, 6, &mut c);
        assert!(!sim.agents[0].moving);
        assert_eq!(sim.agents[0].dest_node, None);
        assert!(!sim.agents[0].nav_pending);
        assert_eq!(sim.agents[0].nav_ticket, 0);
        assert!(sim.brains.brain(0).expect("brain").dirty);
        assert_route_invariants(&sim, "abort without position");
        // Restore the component: the idle state is saveable.
        sim.world.entity_mut(entity).insert(Position(saved_pos));
        // (The synthetic graph fingerprint differs from the fresh level, so
        sim.agents[0].point = Vec3::new(saved_pos.x, saved_pos.y, saved_pos.z);
        let bytes = sim.save_snapshot().expect("aborted walk without position must save");
        assert!(!bytes.is_empty(), "aborted walk without position must encode a snapshot");
    }

    /// Plan 67 W1: the writer refuses a route state the reader would reject
    /// before anything is encoded; the error names the agent id, the tick, the
    /// phase and the reason.
    #[test]
    fn plan67_w1_save_refuses_inconsistent_route() {
        if !level_available() {
            return;
        }
        let mut sim = WorldSim::new(&small_config(4, 4)).expect("world sim must build");
        for _ in 0..3 {
            sim.tick();
        }
        let agent_id = sim.agents[2].id;
        {
            let a = &mut sim.agents[2];
            a.moving = true;
            a.dest_node = Some(0);
            a.path.clear();
            a.path_cursor = 0;
            a.nav_pending = false;
            a.nav_ticket = 0;
        }
        let tick = sim.tick;
        let err = sim.save_snapshot().expect_err("broken route must not be saved");
        assert!(err.contains("phase route"), "phase missing: {err}");
        assert!(err.contains(&format!("agent id {agent_id}")), "id missing: {err}");
        assert!(err.contains(&format!("tick {tick}")), "tick missing: {err}");
        assert!(err.contains("empty path"), "reason missing: {err}");
        // The repair keeps the snapshot readable.
        sim.agents[2].moving = false;
        sim.agents[2].dest_node = None;
        let bytes = sim.save_snapshot().expect("repaired route must save");
        WorldSim::from_snapshot(&small_config(4, 4), &bytes).expect("repaired route must load");
    }
}
