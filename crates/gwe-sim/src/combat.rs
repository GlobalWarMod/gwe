//! Wave 12, task B: real combat domain inside the world simulation (`--combat`).
//!
//! Everything combat-related lives here so the long-standing tick code in
//! `sim.rs` only needs a handful of one-line hooks (sensors skip / combat
//! phases / velocity override / dead-agent skip / Lua damage forwarding /
//! snapshot section).
//!
//! # Model (opt-in, `SimConfig::combat`, default off)
//!
//! * **Teams and hostility**: no factions yet — two synthetic teams by agent
//!   index parity (`team = index & 1`). Every AI target path (`target`,
//!   `los_candidate`, damage reaction, squad alert, hearing, fire and
//!   approach steps) goes through one predicate, `combat_hostile`, which is
//!   based on [`attitude::is_hostile`]: only living agents on opposing teams
//!   can target one another.
//!   Friendly fire is allowed and attributed — a hit from an ally is recorded
//!   in `last_attacker` but never makes the ally a target (plan 72/S1, 70/B2).
//!   The NPC attitude towards the player (friendly-fire penalty) lives in
//!   [`crate::attitude`].
//! * **Health**: the ECS `Agent::hp` (max 100) is the single source of truth;
//!   `hp <= 0` kills the agent (`alive = false`, brain tier forced to
//!   `Tier::Offline`, movement/path cancelled, body stays where it fell).
//! * **Weapon** (per agent, derived deterministically from the index hash,
//!   not from the agent RNG stream):
//!   range 30–40 m, damage 12–20, shot interval 0.6–1.0 s, hit chance
//!   0.55–0.80. `SimConfig::combat_range` / `combat_damage` (non-zero) pin
//!   the corresponding constant for every agent.
//!   A shot rolls `next_f32(agent.rng) < hit_chance`; a hit applies `damage`
//!   to the target and emits a `damage` event to Lua (`GweEvent::Damage`:
//!   `subject = victim agent index`, `number = damage`).
//! * **Ammo**: 30-round magazine; `ACT_RELOAD` is a timed action (2 s) before
//!   `cfg` rounds are restored. Ammo is infinite across reloads.
//! * **Perception** (staggered, `COMBAT_SENSE_STRIDE = 10` ticks = ~6 Hz per
//!   agent): an agent without a target scans every alive enemy of the other
//!   team (opposite parity) within a 45 m 3D radius, nearest wins (ties: lower
//!   index), then needs a clear line of sight. LOS is a physics raycast from
//!   `pos + 0.6 m` to the target's eye; only static level geometry blocks
//!   (other capsules are transparent). All LOS raycasts (acquisition and
//!   shots) share a per-tick budget of [`COMBAT_LOS_BUDGET`]; pending
//!   candidates wait for the next tick. Taking damage also reveals the
//!   attacker (the victim targets it and pre-plans combat).
//! * **GOAP**: the `npc` domain gained `F_OUT_OF_RANGE` and the
//!   `ACT_CLOSE_DISTANCE` action (`engage → close_distance → fire… → finish`
//!   when the target is beyond weapon range, `engage → fire… → finish` in
//!   range). `ACT_FIRE`, `ACT_CLOSE_DISTANCE`, `ACT_RELOAD` and `ACT_HEAL`
//!   are *timed* actions: the commit phase does not step them, this module
//!   does when the timer expires:
//!   * `ACT_FIRE`: waits the weapon interval, needs a live target, range and
//!     a clear LOS (raycast), rolls the hit, applies damage, then advances
//!     the plan. After the step the attacker's WS enemy hp/ammo are re-synced
//!     to reality (the nominal `FIRE_DAMAGE` effect of the domain is not the
//!     real damage).
//!   * `ACT_CLOSE_DISTANCE`: waits until the target is inside weapon range
//!     (straight-line steering towards it, the capsule controller slides on
//!     geometry); after 5 s without closing the target is dropped.
//!   * `ACT_RELOAD`: 2 s, then 30 rounds.
//!   * `ACT_HEAL`: entered when `hp < heal_threshold` (default 40, must be
//!     `<= 40` because the domain heal precondition uses `N_HP < 40`). The
//!     agent stops fighting, retreats (straight-line walking away from its
//!     last attacker while that attacker is alive within 35 m, or up to 80 m
//!     while still targeted by it) and regenerates
//!     +8 hp/s after 0.5 s without taking damage; the heal step completes once
//!     hp reaches 70 (`HEAL_GOAL_HP`). No hp teleport.
//! * **Death**: `hp <= 0` → `alive = false`, `kills`/`deaths` increment;
//!   dead agents are excluded from planning/execution, navigation, movement,
//!   ALife binding, Lua orders (`move_to` rejected) and from
//!   grounded/stuck/sample statistics (commit skips them). Dead bodies keep
//!   their ECS position and physics capsule.
//! * **Determinism**: only the existing per-agent SplitMix64 RNG is used
//!   (shot rolls, victim awareness paths do not consume extra RNG). All
//!   hysteresis is tick/state based; no `thread_rng`, no clock.
//! * **Zero-alloc hot path**: weapons are precomputed in `CombatCtx::new`,
//!   position/scan buffers and the damage-event buffer are reused; no
//!   allocation in `combat_sensors` / `combat_fire` / `combat_velocity`.

use gwe_goap::{ActionId, GoalId};
use gwe_configs::zone_tactics::{Policy as ZonePolicy, WeaponProfile};
use gwe_ai::ReplanReason;
use gwe_world::snapshot::{Reader, SnapshotError, Writer};
use std::collections::BTreeMap;
use crate::lua_bridge::SimNamedEvent;
use crate::attitude;

use super::*;

#[path = "combat/cover.rs"]
mod cover;
#[path = "combat/extra.rs"]
mod extra;
#[path = "combat/mutant_support.rs"]
mod mutant_support;
#[path = "combat/tactics.rs"]
mod tactics;
#[path = "combat/memory.rs"]
mod memory;
pub use mutant_support::MutantSupportMetrics;
use tactics::Maneuver;

// These queues have one entry per slot. The full (tick, slot) key is
// unique, so selecting the oldest prefix gives the exact same service
// order as sorting everything. Only counts are read from the remainder.
fn prioritize(requests: &mut [(u64, u32)], quota: usize) {
    if quota == 0 {
        return;
    }
    if quota < requests.len() {
        requests.select_nth_unstable(quota);
    }
    let count = quota.min(requests.len());
    requests[..count].sort_unstable();
}

#[derive(Clone, Copy, Debug)]
enum CandidateCheck {
    Empty,
    Drop,
    Queue(u64),
}

// The post-volley scan reads immutable health, tier and target data.
// Apply only accepted plans, in stable slot order, after the scan joins.
#[derive(Clone, Copy)]
struct Reaction {
    slot: usize,
    hp: f32,
    rounds: u32,
}

// An ongoing fire action can sync its own GOAP facts on the worker.
// The owner rechecks attempts against targets that healed in earlier slots.
// No damage, event, RNG draw or LOS query runs during preparation.
#[derive(Clone, Copy)]
struct TimedStep {
    slot: usize,
    action: ActionId,
    target: Option<(usize, f32)>,
    ready_tick: u64,
    fire_ready: bool,
}

impl TimedStep {
    fn ongoing_shot(&self, agents: &[AgentSim], combat: &CombatCtx, tick: u64) -> Option<usize> {
        let (target, distance) = self.target?;
        let state = &agents[self.slot].combat;
        (self.action == npc::ACT_FIRE
            && state.timed_action == npc::ACT_FIRE
            // Match combat_prepare_fire before syncing facts or bypassing
            // the owner's movement gate with an already confirmed request.
            && state.maneuver.is_none()
            && state.ammo != 0
            && tick >= self.ready_tick
            && distance <= combat.weapons[self.slot].range)
            .then_some(target)
    }
}

const LOS_CHUNK: usize = 1024;

// Each slot contributes at most one acquisition request. Only the oldest
// quota per chunk can enter the global prefix, but count every valid request.
#[derive(Default)]
struct LosChunk {
    pending: Vec<(u64, u32)>,
    drop_slots: Vec<u32>,
    total: usize,
}

// Set bits in slot order, including candidates owned by dead NPCs. Those
// must still pass through the ordinary validation and cancellation logic.
fn pending_ids(words: &[u64], start: usize) -> impl Iterator<Item = usize> + '_ {
    words.iter().enumerate().flat_map(move |(k, &bits)| {
        let mut rest = bits;
        std::iter::from_fn(move || {
            if rest == 0 {
                return None;
            }
            let id = start + 64 * k + rest.trailing_zeros() as usize;
            rest &= rest - 1;
            Some(id)
        })
    })
}

impl LosChunk {
    fn collect(
        &mut self,
        slots: impl Iterator<Item = usize>,
        quota: usize,
        check: impl Fn(usize) -> CandidateCheck,
    ) {
        self.pending.clear();
        self.drop_slots.clear();
        for i in slots {
            match check(i) {
                CandidateCheck::Empty => {}
                CandidateCheck::Drop => self.drop_slots.push(i as u32),
                CandidateCheck::Queue(since) => self.pending.push((since, i as u32)),
            }
        }
        self.total = self.pending.len();
        if self.total > quota {
            if quota != 0 {
                self.pending.select_nth_unstable(quota);
            }
            self.pending.truncate(quota);
        }
    }
}

fn sense_order(n: usize, offset: usize, slot: usize) -> impl Iterator<Item = usize> {
    let stride = COMBAT_SENSE_STRIDE;
    let first = offset + (slot + stride - offset % stride) % stride;
    (first..n)
        .step_by(stride)
        .chain((slot..offset).step_by(stride))
}

/// Section id of the optional combat snapshot section (wave 12).
pub(crate) const SECTION_COMBAT: u32 = 6;
/// Version of the `Combat` section payload. Version 2 added the wave-18C
/// panic and cover fields; version 3 (plan 67, W2) stores the scheduling age
/// marks `candidate_since_tick` / `contact_checked_tick` so restored combat
/// queues keep the exact age priority. Older versions are rejected: their
/// age marks cannot be reconstructed, which changed the outcome of loaded
/// age marks cannot be reconstructed, which changed the outcome of loaded
/// worlds under quota pressure. The value rules of the section (teams,
/// references, timers, `alive`/`hp`, own-team targets) are one shared set of
/// [`validate_combat_states`]: the reader enforces it on load, the writer gate
/// ([`WorldSim::validate_combat_save_state`]) before a snapshot is encoded, so
/// a payload the reader would reject is never written (plan 72 S1, 70 B2).
const COMBAT_SECTION_VERSION: u32 = 11;
/// Sentinel of `AgentCombat::timed_action` (no timed action tracked).
pub(crate) const NO_ACTION: u32 = u32::MAX;

/// Every `COMBAT_SENSE_STRIDE`-th agent senses on a given tick.
pub(crate) const COMBAT_SENSE_STRIDE: usize = 10;
/// Radius (3D, m) in which an agent looks for an enemy.
pub(crate) const COMBAT_SENSE_RANGE: f32 = 45.0;
/// Shared per-tick LOS raycast budget (target search + fire confirmation).
pub(crate) const COMBAT_LOS_BUDGET: usize = 64;
/// Fire-confirmation reserve of [`COMBAT_LOS_BUDGET`]: target search never
/// spends rays below this reserve, so a stream of candidates behind a wall
/// cannot starve ready shots (plan 58, C2).
pub(crate) const COMBAT_LOS_FIRE_RESERVE: usize = 32;
/// Target-search LOS quota per tick (the rest of [`COMBAT_LOS_BUDGET`] is the
/// fire reserve; unused search rays transfer to fire in the same tick).
pub(crate) const COMBAT_LOS_ACQUIRE_QUOTA: usize = COMBAT_LOS_BUDGET - COMBAT_LOS_FIRE_RESERVE;
/// Stale-contact validations (cheap: no raycast) processed per tick.
pub(crate) const COMBAT_STALE_CHECK_QUOTA: usize = 512;
/// Ready fire requests processed per tick (under overload detailed combat is
/// bounded; the oldest ready shot is served first).
pub(crate) const COMBAT_FIRE_DETAIL_LIMIT: usize = 512;
// Scale the two queues independently, keeping a hard cap even for stress
// populations. Slot count is deterministic across save/load and worker counts.
const MAX_SEARCH: usize = 1024;
pub(super) fn ray_limits(n: usize) -> (usize, usize) {
    (n.div_ceil(COMBAT_SENSE_STRIDE).clamp(COMBAT_LOS_ACQUIRE_QUOTA, MAX_SEARCH),
     n.div_ceil(20).clamp(COMBAT_LOS_FIRE_RESERVE, COMBAT_FIRE_DETAIL_LIMIT))
}
/// Magazine size (rounds).
pub(crate) const COMBAT_MAGAZINE: u32 = 30;
/// Eye height above the agent's ECS `Position` (capsule centre + 0.6 m),
/// shared by the combat LOS/fire raycasts and the shot manager hitscan.
pub(crate) const COMBAT_EYE_HEIGHT: f32 = 0.6;
/// hp/s restored while healing and safe.
pub(crate) const COMBAT_HEAL_RATE: f32 = 8.0;
/// Seconds without taking damage before healing starts.
pub(crate) const COMBAT_HEAL_SAFE_SECS: f32 = 0.5;
/// Seconds an `ACT_RELOAD` takes.
pub(crate) const COMBAT_RELOAD_SECS: f32 = 2.0;
/// Seconds an approach (`ACT_CLOSE_DISTANCE`) may take before the target is dropped.
pub(crate) const COMBAT_APPROACH_TIMEOUT_SECS: f32 = 5.0;
/// Distance (m) to the last attacker up to which a healing agent retreats.
pub(crate) const COMBAT_FLEE_TRIGGER: f32 = 35.0;
/// Distance (m) from the last attacker at which the retreat stops (unless the
/// attacker is still hunting this agent).
pub(crate) const COMBAT_FLEE_SAFE: f32 = 80.0;
/// Weapon range bounds (m).
pub(crate) const WEAPON_RANGE_MIN: f32 = 30.0;
pub(crate) const WEAPON_RANGE_MAX: f32 = 40.0;
/// Weapon damage per hit bounds.
pub(crate) const WEAPON_DAMAGE_MIN: f32 = 12.0;
pub(crate) const WEAPON_DAMAGE_MAX: f32 = 20.0;
/// Shot interval bounds (seconds).
pub(crate) const WEAPON_INTERVAL_MIN_S: f32 = 0.6;
pub(crate) const WEAPON_INTERVAL_MAX_S: f32 = 1.0;
/// Hit chance bounds.
pub(crate) const WEAPON_ACCURACY_MIN: f32 = 0.55;
pub(crate) const WEAPON_ACCURACY_MAX: f32 = 0.80;

// ---- wave 18C: reactions (squad alert, panic, cover, hearing) --------------

/// Radius (m) in which a wounded/killed member alerts its squad mates.
pub(crate) const COMBAT_SQUAD_ALERT_RADIUS: f32 = 40.0;
/// Radius (m) in which a gunshot is heard by enemies without a target.
pub(crate) const COMBAT_HEAR_RADIUS: f32 = 60.0;
/// `hp` at or below which a hit triggers panic (fleeing).
pub(crate) const COMBAT_PANIC_HP: f32 = 20.0;
/// Single-hit damage at or above which a hit triggers panic regardless of hp.
pub(crate) const COMBAT_PANIC_HIT_DAMAGE: f32 = 18.0;
/// Seconds a panic episode lasts before the agent may fight again.
pub(crate) const COMBAT_PANIC_HOLD_SECS: f32 = 3.0;
/// Seconds an agent holds a verified protected position.
pub(crate) const COMBAT_COVER_HOLD_SECS: f32 = 1.5;
/// Squad alerts processed per tick (budget).
pub(crate) const COMBAT_ALERT_BUDGET: usize = 8;
/// Noise (`hear`) events processed per tick (budget).
pub(crate) const COMBAT_HEAR_BUDGET: usize = 8;
/// Per-agent weapon parameters (derived from the agent index, not serialized).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Weapon {
    /// Maximum range in metres (3D distance).
    pub range: f32,
    /// Damage applied on a hit.
    pub damage: f32,
    /// Minimum ticks between two shots.
    pub interval_ticks: u64,
    /// Shot interval in seconds (reporting).
    pub interval_s: f32,
    /// Hit chance in `0..=1`.
    pub hit_chance: f32,
}

#[derive(Clone, Copy, Debug)]
struct LaneStep {
    tick: u64,
    target: usize,
    from: Vec3,
    toward: Vec3,
    side: i8,
    speed: f32,
}

/// Life and combat state. Health and damage apply regardless of the AI mode.
#[derive(Clone, Debug)]
pub(crate) struct AgentCombat {
    /// `false` once the agent died (`hp <= 0`).
    pub alive: bool,
    // Presentation only. Loaded corpses without a timestamp are already settled.
    death_tick: u64,
    /// Synthetic team (`index & 1`).
    pub team: u8,
    /// Current enemy agent index.
    pub target: Option<u32>,
    /// Nearest enemy candidate waiting for an LOS check.
    pub los_candidate: Option<u32>,
    /// Tick of the last shot (the first shot after acquisition waits one interval).
    pub last_shot_tick: u64,
    aim_since: u64,
    /// Rounds left in the magazine.
    pub ammo: u32,
    /// Tick the agent last took damage.
    pub last_damaged_tick: u64,
    /// Last agent that damaged this one — may be an ally: friendly fire is
    /// attributed here but never becomes a target (plan 72/S1).
    pub last_attacker: Option<u32>,
    /// Tick the current timed action was entered.
    pub action_start_tick: u64,
    /// Timed action currently tracked by the combat executor (`NO_ACTION` = none).
    pub timed_action: ActionId,
    /// Healing agent is walking away from its last attacker.
    pub retreating: bool,
    /// Panicking (fleeing): set on low hp / heavy hit, cleared when the timer
    /// expires (wave 18C).
    pub panic: bool,
    /// Tick until which the panic episode lasts.
    pub panic_until_tick: u64,
    /// Legacy cover side preserved for decoding Combat section version 3.
    pub cover_side: i8,
    // Transient fire-lane hints. A previous blocker must pass the fresh
    // geometric test, and steering only consumes a step stamped this tick.
    lane_blocker: Option<usize>,
    lane_step: Option<LaneStep>,
    /// Tick until which an agent holds its verified cover.
    pub cover_until_tick: u64,
    cover_probe: Option<cover::Probe>,
    /// Tick when the pending LOS candidate was first seen (plan 58, C2: age
    /// priority of the target-search queue; serialized since Combat section
    /// version 3, plan 67 W2).
    pub candidate_since_tick: u64,
    /// Tick of the last cheap stale-contact validation of the current target
    /// (plan 58, C2: age priority of the stale-contact queue; serialized
    /// since Combat section version 3, plan 67 W2).
    pub contact_checked_tick: u64,
    maneuver: Option<Maneuver>,
    suppressed_until: u64,
    pressure_source: Option<u32>,
    supporting_until: u64,
    mutant_contact_until: u64,
    zone_retry: Option<(NodeId, u64)>,
    extra: extra::NpcState,
}

impl AgentCombat {
    /// Fresh combat state of agent `index` (alive, full magazine, team parity).
    pub(crate) fn new(index: usize) -> Self {
        Self {
            alive: true,
            death_tick: u64::MAX,
            team: (index & 1) as u8,
            target: None,
            los_candidate: None,
            last_shot_tick: 0,
            aim_since: 0,
            ammo: COMBAT_MAGAZINE,
            last_damaged_tick: 0,
            last_attacker: None,
            action_start_tick: 0,
            timed_action: NO_ACTION,
            retreating: false,
            panic: false,
            panic_until_tick: 0,
            cover_side: 0,
            lane_blocker: None,
            lane_step: None,
            cover_until_tick: 0,
            cover_probe: None,
            candidate_since_tick: 0,
            contact_checked_tick: 0,
            maneuver: None,
            suppressed_until: 0,
            pressure_source: None,
            supporting_until: 0,
            mutant_contact_until: 0,
            zone_retry: None,
            extra: extra::NpcState::default(),
        }
    }

    fn clear_maneuver(&mut self) {
        self.maneuver = None;
        self.cover_until_tick = 0;
        self.cover_probe = None;
    }
}

/// Decoded `Combat` section payload (plan 67, W2/T2): owned state fully
/// validated against the live world before anything is mutated. The commit
/// phase swaps it in without any fallible operation, so a rejected section
/// never touches the live combat or shot state.
pub(crate) struct CombatSnapshot {
    pub(super) states: Vec<AgentCombat>,
    alive_counts: [u32; 2],
    shots: u64,
    hits: u64,
    non_ballistic_hits: u64,
    damage_total: f64,
    deaths: u64,
    combat_los: u64,
    combat_los_blocked: u64,
    retreats: u64,
    squad_alerts: u64,
    hear: u64,
    panics: u64,
    covers: u64,
    sensors_ns_sum: u64,
    fire_ns_sum: u64,
    measured_ticks: u64,
}

/// Timeline constants of the combat executor in ticks (derived from `hz`).
struct CombatTiming {
    aim_ticks: u64,
    reload_ticks: u64,
    heal_safe_ticks: u64,
    approach_timeout_ticks: u64,
    /// Wave 18C: panic episode and cover sidestep durations in ticks.
    panic_ticks: u64,
    shock_ticks: u64,
    cover_ticks: u64,
}

#[path = "combat_spatial.rs"]
mod spatial;

/// World-level combat context: config, weapons, reused buffers and timing sums.
pub(crate) struct CombatCtx {
    /// `--combat`.
    pub enabled: bool,
    /// Fixed weapon range override (`0` = per-agent 30–40 m).
    pub range_override: f32,
    /// Fixed weapon damage override (`0` = per-agent 12–20).
    pub damage_override: f32,
    /// `hp < heal_threshold` triggers the heal goal.
    pub heal_threshold: f32,
    /// Per-agent weapons (index order).
    pub weapons: Vec<Weapon>,
    /// Remaining LOS raycasts of the current tick (sensor rays spent are
    /// already subtracted; what remains is the fire allowance).
    pub los_budget: usize,
    /// Search-phase LOS quota per tick (unused rays transfer to fire in the
    /// same tick; tests may override).
    pub los_acquire_quota: usize,
    /// Fire-confirmation reserve of `COMBAT_LOS_BUDGET` (tests may override).
    pub los_fire_reserve: usize,
    /// Cheap stale-contact validations per tick (tests may override).
    pub stale_check_quota: usize,
    /// Ready fire requests entering detailed combat per tick (tests may override).
    pub fire_detail_limit: usize,
    los_chunks: Vec<LosChunk>,
    /// Reused target-search queue `(candidate since tick, agent index)`.
    acquire_reqs: Vec<(u64, u32)>,
    alternate_los: Vec<AlternateLos>,
    /// Reused fire-confirmation queue `(weapon ready tick, agent index)`.
    fire_reqs: Vec<(u64, u32)>,
    timed_steps: Vec<Vec<TimedStep>>,
    // Scratch for the ordered commit of a parallel preparation pass.
    heal_steps: Vec<bool>,
    /// Reused stale-contact queue `(last validation tick, agent index)`.
    stale_reqs: Vec<(u64, u32)>,
    /// LOS rays requested / granted / rejected by the target-search queue.
    pub los_requests_acquire: u64,
    pub los_granted_acquire: u64,
    pub los_rejected_acquire: u64,
    /// LOS rays requested / granted / rejected by the fire-confirmation queue.
    pub los_requests_fire: u64,
    pub los_granted_fire: u64,
    pub los_rejected_fire: u64,
    /// Stale-contact validations processed / deferred by the check quota.
    pub stale_checked: u64,
    pub stale_deferred: u64,
    /// Ready fire requests deferred by the detailed-combat limit.
    pub fire_detail_deferred: u64,
    /// Ticks between weapon readiness and the shot attempt (sum / max).
    pub fire_ready_wait_sum: u64,
    pub fire_ready_wait_max: u64,
    /// Combat-caused replans split by cause (plan 58, C1).
    pub replan_precondition: u64,
    pub replan_goal_not_reached: u64,
    pub replan_other: u64,
    /// Damage events of the current tick (`(victim agent index, damage)`), reused buffer.
    pub events: Vec<(u64, f64)>,
    /// ECS position copy of the current tick (scan buffer, reused).
    pub pos: Vec<Vec3>,
    listener_blocks: Vec<ListenerBlock>,
    // Empty outside the ordered fire pass and for dense listener sets.
    listener_slots: Vec<u64>,
    // Per-block tactical candidates, refreshed after each volley.
    mutant_support_metrics: MutantSupportMetrics,
    mutant_support_rays_left: usize,
    pub(super) zone_policy: Option<gwe_configs::zone_tactics::Policy>,
    pub(super) zone_weapons: BTreeMap<usize, (u32, WeaponProfile)>,
    zone_stats: [u64; 4],
    squad_threats: BTreeMap<u32, Vec<memory::ThreatReport>>,
    tactical_slots: Vec<Vec<usize>>,
    reaction_slots: Vec<Vec<Reaction>>,
    // Hearing also requires a free LOS candidate. Keep this subset
    // through the volley so only the first eligible shot wins.
    hearing_slots: Vec<u64>,
    dense_hearing: bool,
    hearing_ranges: Vec<Vec<u64>>,
    /// `1` for alive agents of the current tick (scan buffer, reused).
    // Rebuilt alongside the large sensor snapshot, consumed before firing.
    scan_pending: Vec<u64>,
    pub scan_alive: Vec<u8>,
    // Perception stays frozen during a volley. Steering observes deaths
    // caused by this tick's confirmed fire and projectiles.
    pub(super) steering_alive: Vec<u8>,
    search: spatial::Search,
    #[cfg(test)]
    pub(super) tactics_metrics: Option<TacticsMetrics>,
    /// Alive agents per team.
    pub alive_counts: [u32; 2],
    /// Tick constants.
    timing: CombatTiming,
    /// Accumulated `sim/combat_sensors` nanoseconds since `reset_stats`.
    pub sensors_ns_sum: u64,
    /// Accumulated `sim/combat_fire` nanoseconds since `reset_stats`.
    pub fire_ns_sum: u64,
    /// Ticks accumulated in the combat phase timers.
    pub measured_ticks: u64,
    /// Squad alerts that may still be processed this tick (wave 18C).
    pub alert_budget: usize,
    /// Noise (`hear`) events that may still be processed this tick.
    pub hear_budget: usize,
    /// Squad alerts emitted (`squad_alert`, wave 18C).
    pub squad_alerts: u64,
    /// Noise events processed (`hear`, wave 18C).
    pub hear: u64,
    /// Panic starts (low hp / heavy hit, wave 18C).
    pub panics: u64,
    /// Cover positions successfully reached and verified.
    pub covers: u64,
}

/// Public combat diagnostics snapshot (reporting/tests).
#[derive(Clone, Copy, Debug, Default)]
pub struct CombatSummary {
    /// Whether combat is enabled.
    pub enabled: bool,
    /// Agents with a current target.
    pub targets: usize,
    /// Agents whose brain currently runs a combat plan (`GOAL_COMBAT`).
    pub engaged: usize,
    /// Agents whose current plan step is `heal`.
    pub healing: usize,
    /// Agents retreating while healing.
    pub retreating: usize,
    /// Alive agents.
    pub alive: usize,
    /// Dead agents.
    pub dead: usize,
    /// Alive agents of team 0 (even indices).
    pub alive_team0: usize,
    /// Alive agents of team 1 (odd indices).
    pub alive_team1: usize,
    /// Average weapon range (m).
    pub avg_range: f32,
    /// Average weapon damage.
    pub avg_damage: f32,
    /// Average shot interval (s).
    pub avg_interval_s: f32,
    /// Average hit chance.
    pub avg_accuracy: f32,
    /// Agents currently panicking (wave 18C).
    pub panicking: usize,
    /// Agents currently holding verified cover.
    pub covering: usize,
    /// Squad alerts emitted (`squad_alert`).
    pub squad_alerts: u64,
    /// Noise events processed (`hear`).
    pub hear: u64,
    /// Panic starts.
    pub panics: u64,
    /// Cover positions successfully reached and verified.
    pub covers: u64,
    /// Target-search LOS rays requested / granted / rejected (plan 58, C2).
    pub los_requests_acquire: u64,
    /// Granted target-search rays.
    pub los_granted_acquire: u64,
    /// Target-search requests left waiting for the quota.
    pub los_rejected_acquire: u64,
    /// Fire-confirmation LOS rays requested / granted / rejected (plan 58, C2).
    pub los_requests_fire: u64,
    /// Granted fire-confirmation rays.
    pub los_granted_fire: u64,
    /// Ready shots left waiting for the fire reserve / detail limit.
    pub los_rejected_fire: u64,
    /// Stale-contact validations processed / deferred (plan 58, C2).
    pub stale_checked: u64,
    /// Stale-contact validations deferred by the check quota.
    pub stale_deferred: u64,
    /// Ready fire requests deferred by the detailed-combat limit.
    pub fire_detail_deferred: u64,
    /// Ticks between weapon readiness and the shot attempt (sum / max).
    pub fire_ready_wait_sum: u64,
    /// Longest wait from weapon readiness to a shot attempt (ticks).
    pub fire_ready_wait_max: u64,
    /// Combat-caused replans split by cause (plan 58, C1).
    pub replan_precondition: u64,
    /// Combat-caused replans after a plan ended without reaching its goal.
    pub replan_goal_not_reached: u64,
    /// Combat-caused replans for target/range/contact changes.
    pub replan_other: u64,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct TacticsMetrics {
    pub(super) nav_wait: Vec<u64>,
    acquire_wait: Vec<u64>,
    fire_wait: Vec<u64>,
    last_shot: Vec<Option<(u64, usize)>>,
    first_contact: Vec<(Option<u64>, Option<(u64, usize)>)>,
    assigned: u64,
    completed: u64,
    held_fire: u64,
    blocked_since: std::collections::BTreeMap<usize, (usize, u64)>,
    resumed_ticks: Vec<u64>,
    switched: usize,
    flank_arrivals: u64,
    flank_assignments: u64,
    flank_cancellations: std::collections::BTreeMap<tactics::FlankEnd, u64>,
}

/// SplitMix64 finalizer.
#[inline]
fn mix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Uniform float in `[0, 1)` from a 64-bit hash.
#[inline]
fn u01(h: u64) -> f32 {
    ((h >> 40) as f32) / ((1u32 << 24) as f32)
}

/// Derives the weapon of agent `index` from a fixed hash of its index.
fn weapon_for(index: usize, hz: u32, range_override: f32, damage_override: f32) -> Weapon {
    let base = 0x9E37_79B9_7F4A_7C15u64
        ^ ((index as u64).wrapping_add(1)).wrapping_mul(0xD1B5_4A32_D192_ED03);
    let h0 = mix64(base);
    let h1 = mix64(base ^ 0xA5A5_A5A5_5A5A_5A5A);
    let h2 = mix64(base ^ 0x3C3C_C3C3_9696_6969);
    let h3 = mix64(base ^ 0x0F0F_F0F0_1234_5678);
    let range = if range_override > 0.0 {
        range_override
    } else {
        WEAPON_RANGE_MIN + u01(h0) * (WEAPON_RANGE_MAX - WEAPON_RANGE_MIN)
    };
    let damage = if damage_override > 0.0 {
        damage_override
    } else {
        WEAPON_DAMAGE_MIN + u01(h1) * (WEAPON_DAMAGE_MAX - WEAPON_DAMAGE_MIN)
    };
    let interval_s = WEAPON_INTERVAL_MIN_S + u01(h2) * (WEAPON_INTERVAL_MAX_S - WEAPON_INTERVAL_MIN_S);
    let interval_ticks = ((interval_s * hz.max(1) as f32).round() as u64).max(1);
    let hit_chance = WEAPON_ACCURACY_MIN + u01(h3) * (WEAPON_ACCURACY_MAX - WEAPON_ACCURACY_MIN);
    Weapon {
        range,
        damage,
        interval_ticks,
        interval_s,
        hit_chance,
    }
}

/// Whether `action` is a combat action timed by this module (commit does not step it).
#[inline]
pub(crate) fn is_timed_action(action: ActionId) -> bool {
    matches!(
        action,
        npc::ACT_FIRE | npc::ACT_CLOSE_DISTANCE | npc::ACT_RELOAD | npc::ACT_HEAL
    )
}

fn onoff(v: bool) -> &'static str {
    if v {
        "enabled"
    } else {
        "disabled"
    }
}

impl CombatCtx {
    // Preallocate only scratch that the first perception pass rebuilds.
    // No target selection, world reads, or changes to pending requests.
    pub(super) fn warm_scan(&mut self, n: usize) {
        if !self.enabled || !crowd_parallel(n) { return; }
        let count = n.div_ceil(CROWD_CHUNK);
        if n >= 24_000 && self.listener_blocks.is_empty() {
            self.listener_blocks.resize(count * (CROWD_CHUNK / 8), ListenerBlock::default());
            std::hint::black_box(self.listener_blocks.as_slice());
            self.listener_blocks.clear();
        }
        let queries = n.div_ceil(COMBAT_SENSE_STRIDE);
        self.search.queries.reserve(queries.saturating_sub(self.search.queries.len()));
        if self.los_chunks.is_empty() {
            // The first two staggered scans can both be pending before
            // the acquisition quota catches up. Keep slot order unchanged.
            let expected = 2 * LOS_CHUNK.div_ceil(COMBAT_SENSE_STRIDE);
            self.los_chunks.resize_with(n.div_ceil(LOS_CHUNK), || LosChunk {
                pending: Vec::with_capacity(expected),
                ..LosChunk::default()
            });
        }
        if self.timed_steps.is_empty() {
            self.timed_steps.resize_with(count, Vec::new);
        }
    }


    /// Builds the context of a world with `n` agents at tick rate `hz`.
    pub(crate) fn new(config: &SimConfig, n: usize, hz: u32) -> Result<Self, String> {
        if !config.combat_range.is_finite() || config.combat_range < 0.0 {
            return Err("--combat-range must be a finite non-negative number".to_owned());
        }
        if !config.combat_damage.is_finite() || config.combat_damage < 0.0 {
            return Err("--combat-damage must be a finite non-negative number".to_owned());
        }
        if !config.heal_threshold.is_finite()
            || config.heal_threshold <= 0.0
            || config.heal_threshold > npc::HEAL_THRESHOLD
        {
            return Err(format!(
                "--heal-threshold must be in (0, {}]",
                npc::HEAL_THRESHOLD
            ));
        }
        let weapons = (0..n)
            .map(|i| weapon_for(i, hz, config.combat_range, config.combat_damage))
            .collect();
        let secs_to_ticks = |s: f32| ((s * hz.max(1) as f32).round() as u64).max(1);
        let timing = CombatTiming {
            aim_ticks: secs_to_ticks(0.1),
            reload_ticks: secs_to_ticks(COMBAT_RELOAD_SECS),
            heal_safe_ticks: secs_to_ticks(COMBAT_HEAL_SAFE_SECS),
            approach_timeout_ticks: secs_to_ticks(COMBAT_APPROACH_TIMEOUT_SECS),
            panic_ticks: secs_to_ticks(COMBAT_PANIC_HOLD_SECS),
            shock_ticks: secs_to_ticks(0.25),
            cover_ticks: secs_to_ticks(COMBAT_COVER_HOLD_SECS),
        };
        Ok(Self {
            enabled: config.combat,
            range_override: config.combat_range,
            damage_override: config.combat_damage,
            heal_threshold: config.heal_threshold,
            weapons,
            los_budget: COMBAT_LOS_BUDGET,
            los_acquire_quota: COMBAT_LOS_ACQUIRE_QUOTA,
            los_fire_reserve: COMBAT_LOS_FIRE_RESERVE,
            stale_check_quota: COMBAT_STALE_CHECK_QUOTA,
            fire_detail_limit: COMBAT_FIRE_DETAIL_LIMIT,
            los_chunks: Vec::new(),
            acquire_reqs: Vec::new(),
            alternate_los: Vec::new(),
            fire_reqs: Vec::new(),
            timed_steps: Vec::new(),
            heal_steps: Vec::new(),
            stale_reqs: Vec::new(),
            los_requests_acquire: 0,
            los_granted_acquire: 0,
            los_rejected_acquire: 0,
            los_requests_fire: 0,
            los_granted_fire: 0,
            los_rejected_fire: 0,
            stale_checked: 0,
            stale_deferred: 0,
            fire_detail_deferred: 0,
            fire_ready_wait_sum: 0,
            fire_ready_wait_max: 0,
            replan_precondition: 0,
            replan_goal_not_reached: 0,
            replan_other: 0,
            events: Vec::with_capacity(64),
            pos: vec![Vec3::ZERO; n],
            listener_blocks: Vec::new(),
            listener_slots: Vec::new(),
            mutant_support_metrics: MutantSupportMetrics::default(),
            mutant_support_rays_left: COMBAT_ALERT_BUDGET,
            zone_policy: None,
            zone_weapons: BTreeMap::new(),
            zone_stats: [0; 4],
            squad_threats: BTreeMap::new(),
            tactical_slots: Vec::new(),
            reaction_slots: Vec::new(),
            hearing_slots: Vec::new(),
            dense_hearing: false,
            hearing_ranges: Vec::new(),
            scan_pending: Vec::new(),
            scan_alive: vec![0u8; n],
            steering_alive: vec![0u8; n],
            search: spatial::Search::default(),
            #[cfg(test)]
            tactics_metrics: None,
            alive_counts: [(n + 1) as u32 / 2, (n / 2) as u32],
            timing,
            sensors_ns_sum: 0,
            fire_ns_sum: 0,
            measured_ticks: 0,
            alert_budget: COMBAT_ALERT_BUDGET,
            hear_budget: COMBAT_HEAR_BUDGET,
            squad_alerts: 0,
            hear: 0,
            panics: 0,
            covers: 0,
        })
    }

    /// Resets the combat phase timers (called from [`WorldSim::reset_stats`]).
    pub(crate) fn reset_times(&mut self) {
        self.sensors_ns_sum = 0;
        self.fire_ns_sum = 0;
        self.measured_ticks = 0;
        // Wave 18C reaction counters reset together with the tick counters.
        self.squad_alerts = 0;
        self.hear = 0;
        self.panics = 0;
        self.covers = 0;
        // Plan 58 C2/C1 diagnostics reset with the other combat counters.
        self.los_requests_acquire = 0;
        self.los_granted_acquire = 0;
        self.los_rejected_acquire = 0;
        self.los_requests_fire = 0;
        self.los_granted_fire = 0;
        self.los_rejected_fire = 0;
        self.stale_checked = 0;
        self.stale_deferred = 0;
        self.fire_detail_deferred = 0;
        self.fire_ready_wait_sum = 0;
        self.fire_ready_wait_max = 0;
        self.replan_precondition = 0;
        self.replan_goal_not_reached = 0;
        self.replan_other = 0;
    }
    /// Records one measured tick's combat phase times (nanoseconds).
    pub(crate) fn record_times(&mut self, sensors_ns: u64, fire_ns: u64) {
        self.sensors_ns_sum += sensors_ns;
        self.fire_ns_sum += fire_ns;
        self.measured_ticks += 1;
    }
}

/// Immutable sensor snapshot in blocks of eight, prepared alongside the
/// existing position scan. No mutable AI or faction data in the distance loop.
#[derive(Clone, Copy, Default)]
struct ListenerBlock {
    x: wide::f32x8,
    y: wide::f32x8,
    z: wide::f32x8,
}

impl ListenerBlock {
    fn pack(p: &[Vec3]) -> Self {
        let p = p.first_chunk::<8>().unwrap();
        Self { x: p.map(|a| a.x).into(), y: p.map(|a| a.y).into(), z: p.map(|a| a.z).into() }
    }

    #[inline]
    fn mask<const ALERT: bool>(&self, origin: Vec3, r2: f32) -> u32 {
        let dx = self.x - origin.x;
        let dy = self.y - origin.y;
        let dz = self.z - origin.z;
        let d2 = dx * dx + dy * dy + dz * dz;
        if ALERT { !d2.simd_gt(r2).to_bitmask() & 255 } else { d2.simd_le(r2).to_bitmask() }
    }
}

const HEAR_RADIUS_SQ: f32 = COMBAT_HEAR_RADIUS * COMBAT_HEAR_RADIUS;

fn hearing_range(blocks: &[ListenerBlock], positions: &[Vec3], origin: Vec3, out: &mut Vec<u64>) {
    debug_assert_eq!(blocks.len(), positions.len() / 8);
    out.clear();
    out.reserve(positions.len().div_ceil(64));
    // Form one listener word from eight SIMD masks. Keep the final
    // incomplete word and the scalar tail in the same slot numbering.
    let mut full = blocks.chunks_exact(8);
    for chunk in &mut full {
        let masks = chunk.first_chunk::<8>().unwrap()
            .each_ref().map(|b| b.mask::<false>(origin, HEAR_RADIUS_SQ) as u8);
        out.push(u64::from_le_bytes(masks));
    }
    if !full.remainder().is_empty() {
        let mut masks = [0; 8];
        for (dst, block) in masks.iter_mut().zip(full.remainder()) {
            *dst = block.mask::<false>(origin, HEAR_RADIUS_SQ) as u8;
        }
        out.push(u64::from_le_bytes(masks));
    }
    out.resize(positions.len().div_ceil(64), 0);
    for (i, &p) in positions.iter().enumerate().skip(blocks.len() * 8) {
        let d = p - origin;
        if d.x * d.x + d.y * d.y + d.z * d.z <= HEAR_RADIUS_SQ {
            out[i / 64] |= 1 << (i % 64);
        }
    }
}

/// Keep the large AgentSim records cold for out-of-range listeners. Form a
/// mask over adjacent positions first, then visit only matching slots. The
/// query borrows the scan buffer for a single call so a hit may synchronously
/// change another actor's AI without borrowing the world through the scan.
#[derive(Default)]
struct ListenerScan {
    excluded: u64,
    base: usize,
    mask: u32,
}

impl ListenerScan {
    // All NPCs use team = slot & 1, including on respawn and restore.
    // Each 64-slot word starts on team zero. Skip friendly slots before
    // distance checks, but keep the authoritative hostility check on hits.
    fn opponents(team: u8) -> Self {
        const EVEN: u64 = 0x5555_5555_5555_5555;
        Self { excluded: if team == 0 { EVEN } else { !EVEN }, ..Self::default() }
    }

    // Only geometry can be shared across the volley. A listener may acquire
    // or lose its target between shots, even inside a single mask word.
    fn next_audible(
        &mut self,
        combat: &CombatCtx,
        n: usize,
        origin: Vec3,
        ranges: &[u64],
    ) -> Option<usize> {
        if ranges.is_empty() {
            return self.next_candidate::<false>(combat, n, origin, HEAR_RADIUS_SQ);
        }
        while let Some(&near) = ranges.get(self.base / 64) {
            let word = combat.hearing_slots[self.base / 64];
            let pending = near & word & !self.excluded & (u64::MAX << (self.base % 64));
            let start = self.base & !63;
            if pending != 0 {
                let slot = start + pending.trailing_zeros() as usize;
                self.base = slot + 1;
                return Some(slot);
            }
            self.base = start + 64;
        }
        None
    }

    /// Walk a conservative set of targetless agents in the same slot order.
    /// A target acquired after capture is rechecked by the caller. A loss is
    /// added immediately, including when a previous shot caused panic.
    #[inline]
    fn next_candidate<const ALERT: bool>(
        &mut self, combat: &CombatCtx, n: usize, origin: Vec3, r2: f32,
    ) -> Option<usize> {
        let slots = if !ALERT && !combat.hearing_slots.is_empty() {
            &combat.hearing_slots
        } else {
            &combat.listener_slots
        };
        if slots.is_empty() || (!ALERT && combat.dense_hearing) {
            return self.next::<ALERT>(&combat.pos[..n], &combat.listener_blocks, slots, origin, r2);
        }
        while let Some(&word) = slots.get(self.base / 64) {
            let pending = word & !self.excluded & (u64::MAX << (self.base % 64));
            let start = self.base & !63;
            if pending == 0 {
                self.base = start + 64;
                continue;
            }
            let slot = start + pending.trailing_zeros() as usize;
            self.base = slot + 1;
            let p = combat.pos[slot];
            let dx = p.x - origin.x;
            let dy = p.y - origin.y;
            let dz = p.z - origin.z;
            let d2 = dx * dx + dy * dy + dz * dz;
            let inside = if ALERT { !(d2 > r2) } else { d2 <= r2 };
            if inside {
                return Some(slot);
            }
        }
        None
    }

    #[inline]
    fn next<const ALERT: bool>(
        &mut self, positions: &[Vec3], blocks: &[ListenerBlock], slots: &[u64], origin: Vec3, r2: f32,
    ) -> Option<usize> {
        loop {
            if self.mask != 0 {
                let lane = self.mask.trailing_zeros() as usize;
                self.mask &= self.mask - 1;
                return Some(self.base - 8 + lane);
            }
            if self.base >= positions.len() {
                return None;
            }
            let inside = |p: Vec3| {
                let dx = p.x - origin.x;
                let dy = p.y - origin.y;
                let dz = p.z - origin.z;
                let d2 = dx * dx + dy * dy + dz * dz;
                if ALERT { !(d2 > r2) } else { d2 <= r2 }
            };
            let rest = &positions[self.base..];
            if let Some(block) = blocks.get(self.base / 8) {
                let word = slots.get(self.base / 64).copied().unwrap_or(u64::MAX);
                let eligible = ((word & !self.excluded) >> (self.base % 64)) as u8;
                if eligible != 0 {
                    self.mask = block.mask::<ALERT>(origin, r2) & u32::from(eligible);
                }
                self.base += 8;
            } else {
                for &p in rest {
                    self.base += 1;
                    let slot = self.base - 1;
                    let word = slots.get(slot / 64).copied().unwrap_or(u64::MAX);
                    if word & !self.excluded & (1 << (slot % 64)) != 0 && inside(p) {
                        return Some(self.base - 1);
                    }
                }
            }
        }
    }
}

impl WorldSim {
    // ---- public diagnostics -------------------------------------------------

    /// Whether real combat (`--combat`) is enabled.
    #[inline]
    pub fn combat_enabled(&self) -> bool {
        self.combat.enabled
    }

    /// Life reflects authoritative damage even when combat AI is disabled.
    #[inline]
    pub fn agent_alive(&self, index: usize) -> bool {
        self.agents.get(index).is_some_and(|a| !a.removed && a.combat.alive)
    }

    /// Completed simulation tick of the most recent combat shot by this living NPC.
    pub fn agent_last_shot_tick(&self, index: usize) -> Option<u64> {
        let agent = self.agents.get(index)?;
        let tick = agent.combat.last_shot_tick;
        (!agent.removed && agent.combat.alive && tick != 0 && tick <= self.tick).then_some(tick)
    }

    /// Simulation tick when this NPC died, if known in the current world.
    pub fn agent_death_tick(&self, index: usize) -> Option<u64> {
        let agent = self.agents.get(index)?;
        let tick = agent.combat.death_tick;
        (!agent.removed && !agent.combat.alive && tick != u64::MAX).then_some(tick)
    }

    /// Completed ticks since lethal damage. A restored corpse with unknown
    /// history uses the terminal pose, even immediately after loading.
    #[inline]
    pub fn agent_death_age(&self, index: usize) -> u32 {
        match self.agents.get(index) {
            Some(a) if !a.removed && !a.combat.alive => self.tick
                .checked_sub(a.combat.death_tick)
                .unwrap_or(u64::MAX)
                .min(u32::MAX as u64) as u32,
            _ => 0,
        }
    }

    /// Active NPC reload interval in completed simulation ticks, with an
    /// exclusive end. The executor starts actions before committing motion.
    pub fn agent_reload_window(&self, index: usize) -> Option<(u64, u64)> {
        let agent = self.agents.get(index)?;
        let combat = &agent.combat;
        if !self.combat.enabled || agent.removed || !combat.alive || combat.timed_action != npc::ACT_RELOAD {
            return None;
        }
        let start = combat.action_start_tick.saturating_add(1);
        let end = start.saturating_add(self.combat.timing.reload_ticks);
        (start <= self.tick && self.tick < end).then_some((start, end))
    }

    /// ECS health of agent `index`.
    pub fn agent_hp(&self, index: usize) -> f32 {
        self.agents
            .get(index)
            .and_then(|a| self.world.get::<Agent>(a.entity))
            .map(|a| a.hp)
            .unwrap_or(0.0)
    }

    /// Rounds left in agent `index`'s magazine.
    #[inline]
    pub fn agent_ammo(&self, index: usize) -> u32 {
        self.agents.get(index).map_or(0, |a| a.combat.ammo)
    }

    /// Current combat target of agent `index` (agent index).
    #[inline]
    pub fn agent_combat_target(&self, index: usize) -> Option<usize> {
        self.agents
            .get(index)
            .and_then(|a| a.combat.target)
            .map(|t| t as usize)
    }

    /// Synthetic team of agent `index`.
    #[inline]
    pub fn agent_team(&self, index: usize) -> u8 {
        self.agents.get(index).map_or(0, |a| a.combat.team)
    }

    // ---- plan 72/S1 + 70/B2: attitude towards the player --------------------

    /// Attitude of agent `index` towards the local player (`None` for an
    /// invalid index). Agents start `Neutral`; see [`crate::attitude`].
    #[inline]
    pub fn agent_attitude(&self, index: usize) -> Option<attitude::Attitude> {
        self.agents.get(index).map(|a| a.attitude.attitude())
    }

    /// Numeric attitude score of agent `index` (`None` for an invalid index).
    #[inline]
    pub fn agent_attitude_score(&self, index: usize) -> Option<i32> {
        self.agents.get(index).map(|a| a.attitude.score())
    }

    /// Attitude of agent `index` towards the local player, over the unified
    /// hostility predicate ([`attitude::is_hostile`]): `true` only for
    /// `Attitude::Hostile`, `false` for `Neutral`, `Friendly` and an invalid
    /// index.
    #[inline]
    pub fn is_hostile_to_player(&self, index: usize) -> bool {
        self.agents
            .get(index)
            .map_or(false, |a| a.attitude.is_hostile())
    }

    /// Sets the attitude class of agent `index` at the representative score of
    /// that class (spawn / ALife setup); `false` for an invalid index.
    pub fn set_agent_attitude(&mut self, index: usize, attitude: attitude::Attitude) -> bool {
        match self.agents.get_mut(index) {
            Some(a) => {
                a.attitude = attitude::AttitudeState::from_attitude(attitude);
                true
            }
            None => false,
        }
    }

    /// Host hook of the local player weapon (plan 72B): one player hit on
    /// agent `index` applies the friendly-fire attitude penalty of
    /// [`attitude::player_hit_penalty`] (`damage` dealt, `distance_m` of the
    /// shot, `in_combat` = the player is fighting hostile NPCs, see
    /// [`WorldSim::player_in_combat`]).
    ///
    /// Returns `None` for an invalid index or a dead agent (a corpse is not
    /// hostile); a lethal hit resets the attitude through
    /// [`WorldSim::combat_kill`]. The score is part of the Sim snapshot.
    pub fn apply_player_hit(
        &mut self,
        index: usize,
        damage: f32,
        distance_m: f32,
        in_combat: bool,
    ) -> Option<attitude::AttitudeOutcome> {
        let agent = self.agents.get_mut(index)?;
        if !agent.combat.alive {
            return None;
        }
        Some(agent.attitude.apply_player_hit(damage, distance_m, in_combat))
    }

    /// Living agents that are hostile to the player.
    pub fn hostile_agents_to_player(&self) -> usize {
        self.agents
            .iter()
            .filter(|a| a.combat.alive && a.attitude.is_hostile())
            .count()
    }

    /// Whether the player is in a fight with hostile NPCs: at least one living
    /// agent is hostile to the player. This is the `in_combat` context of the
    /// friendly-fire penalty (plan 72B wires it from the live fight).
    pub fn player_in_combat(&self) -> bool {
        self.hostile_agents_to_player() > 0
    }

    /// Combat diagnostics snapshot.
    pub fn combat_summary(&self) -> CombatSummary {
        let mut s = CombatSummary {
            enabled: self.combat.enabled,
            ..CombatSummary::default()
        };
        let n = self.agents.len();
        if n == 0 {
            return s;
        }
        let mut present = 0usize;
        let mut alive = 0usize;
        let mut team0 = 0usize;
        let mut team1 = 0usize;
        for i in 0..n {
            if self.agents[i].removed {
                continue;
            }
            present += 1;
            let c = &self.agents[i].combat;
            if c.alive {
                alive += 1;
                if c.team == 0 {
                    team0 += 1;
                } else {
                    team1 += 1;
                }
            }
            if c.target.is_some() {
                s.targets += 1;
            }
            if c.retreating {
                s.retreating += 1;
            }
            if c.panic && self.tick < c.panic_until_tick {
                s.panicking += 1;
            }
            if c.maneuver.is_some_and(|m| m.support.is_none()) && self.tick < c.cover_until_tick {
                s.covering += 1;
            }
            if let Some(brain) = self.brains.brain(i) {
                if brain.goal == Some(npc::GOAL_COMBAT) {
                    s.engaged += 1;
                }
                if !brain.dirty && brain.has_plan() && brain.current_action() == Some(npc::ACT_HEAL)
                {
                    s.healing += 1;
                }
            }
        }
        let mut r = 0.0f32;
        let mut d = 0.0f32;
        let mut t = 0.0f32;
        let mut a = 0.0f32;
        for w in &self.combat.weapons {
            r += w.range;
            d += w.damage;
            t += w.interval_s;
            a += w.hit_chance;
        }
        let cnt = self.combat.weapons.len().max(1) as f32;
        s.avg_range = r / cnt;
        s.avg_damage = d / cnt;
        s.avg_interval_s = t / cnt;
        s.avg_accuracy = a / cnt;
        s.alive = alive;
        s.dead = present - alive;
        s.alive_team0 = team0;
        s.alive_team1 = team1;
        s.squad_alerts = self.combat.squad_alerts;
        s.hear = self.combat.hear;
        s.panics = self.combat.panics;
        s.covers = self.combat.covers;
        s.los_requests_acquire = self.combat.los_requests_acquire;
        s.los_granted_acquire = self.combat.los_granted_acquire;
        s.los_rejected_acquire = self.combat.los_rejected_acquire;
        s.los_requests_fire = self.combat.los_requests_fire;
        s.los_granted_fire = self.combat.los_granted_fire;
        s.los_rejected_fire = self.combat.los_rejected_fire;
        s.stale_checked = self.combat.stale_checked;
        s.stale_deferred = self.combat.stale_deferred;
        s.fire_detail_deferred = self.combat.fire_detail_deferred;
        s.fire_ready_wait_sum = self.combat.fire_ready_wait_sum;
        s.fire_ready_wait_max = self.combat.fire_ready_wait_max;
        s.replan_precondition = self.combat.replan_precondition;
        s.replan_goal_not_reached = self.combat.replan_goal_not_reached;
        s.replan_other = self.combat.replan_other;
        s
    }

    /// Average wall time (ms/tick) of `sim/combat_sensors` and `sim/combat_fire`.
    pub fn combat_phase_avg_ms(&self) -> (f64, f64) {
        let ticks = self.combat.measured_ticks;
        if ticks == 0 {
            return (0.0, 0.0);
        }
        let f = ticks as f64;
        (
            self.combat.sensors_ns_sum as f64 / f / 1e6,
            self.combat.fire_ns_sum as f64 / f / 1e6,
        )
    }

    // ---- small helpers ------------------------------------------------------

    /// ECS position of agent `i`.
    #[inline]
    pub(crate) fn combat_ecs_pos(&self, i: usize) -> Vec3 {
        Self::combat_position(&self.world, self.agents[i].entity)
    }

    fn combat_position(world: &World, entity: Entity) -> Vec3 {
        world
            .get::<Position>(entity)
            .map(|p| Vec3::new(p.0.x, p.0.y, p.0.z))
            .unwrap_or(Vec3::ZERO)
    }

    /// ECS health of agent `i`.
    #[inline]
    pub(crate) fn combat_hp(&self, i: usize) -> f32 {
        self.world
            .get::<Agent>(self.agents[i].entity)
            .map(|a| a.hp)
            .unwrap_or(0.0)
    }

    /// Writes ECS health of agent `i`.
    #[inline]
    pub(crate) fn combat_set_hp(&mut self, i: usize, hp: f32) {
        let entity = self.agents[i].entity;
        if let Some(mut a) = self.world.get_mut::<Agent>(entity) {
            a.hp = hp;
        }
    }

    /// Single hostility predicate of every AI target path (plan 72/S1,
    /// 70/B2): `true` only when `i` may treat `t` as a target. Delegates to
    /// [`attitude::is_hostile`], so the synthetic team and the player
    /// attitude follow one rule: an agent of the same team is never a target
    /// (an ally that just hit this agent stays an ally — friendly fire is
    /// only attributed through `last_attacker`).
    #[inline]
    fn combat_hostile(&self, i: usize, t: usize) -> bool {
        Self::agents_hostile(&self.agents, i, t)
    }

    #[inline]
    pub(super) fn agents_hostile(agents: &[AgentSim], i: usize, t: usize) -> bool {
        let (Some(a), Some(b)) = (agents.get(i), agents.get(t)) else {
            return false;
        };
        a.combat.alive
            && b.combat.alive
            && attitude::is_hostile(
                attitude::Combatant::Agent {
                    team: a.combat.team,
                    attitude: a.attitude.attitude(),
                },
                attitude::Combatant::Agent {
                    team: b.combat.team,
                    attitude: b.attitude.attitude(),
                },
            )
    }

    fn agents_target_hostile(agents: &[AgentSim], i: usize, t: usize, tick: u64) -> bool {
        Self::agents_hostile(agents, i, t) || agents.get(i).zip(agents.get(t)).is_some_and(|(a, b)| {
            a.combat.alive && b.combat.alive && !b.removed
                && a.combat.target == Some(t as u32) && tick < a.combat.mutant_contact_until
        })
    }

    /// Whether at least one living agent is hostile to `i`. With the two
    /// synthetic teams the hostile set is exactly the opposite team.
    #[inline]
    fn has_hostile_alive(&self, i: usize) -> bool {
        let team = self.agents.get(i).map_or(0, |a| a.combat.team);
        let other = (1 - team) as usize;
        self.combat.alive_counts.get(other).copied().unwrap_or(0) > 0
    }

    /// Distance between agents `i` and `j` from the scan buffer.
    #[inline]
    fn combat_pos_dist(&self, i: usize, j: usize) -> f32 {
        Self::scan_distance(&self.combat.pos, i, j)
    }

    #[inline]
    fn scan_distance(pos: &[Vec3], i: usize, j: usize) -> f32 {
        let a = pos[i];
        let b = pos[j];
        let dx = b.x - a.x;
        let dy = b.y - a.y;
        let dz = b.z - a.z;
        (dx * dx + dy * dy + dz * dz).sqrt()
    }

    /// Whether the brain of `i` is currently executing the timed `heal` step.
    #[inline]
    fn combat_is_healing(&self, i: usize) -> bool {
        self.brains
            .brain(i)
            .map_or(false, |b| !b.dirty && b.has_plan() && b.current_action() == Some(npc::ACT_HEAL))
    }

    /// Whether agent `i` is in an active panic episode (wave 18C).
    #[inline]
    fn combat_is_panicking(&self, i: usize) -> bool {
        let c = &self.agents[i].combat;
        c.panic && self.tick < c.panic_until_tick
    }

    /// Queues one named gameplay event to Lua (`gwe.events.on(name, fn)`);
    /// no-op without `--lua`.
    pub(crate) fn combat_projectile_event(&mut self, shooter:u32, target:usize, damage:f32) {
        self.combat.events.push((target as u64, f64::from(damage)));
        self.combat_emit_named(SimNamedEvent::Hit {
            attacker: shooter, victim: target as u32, damage,
        });
    }

    fn combat_emit_named(&mut self, event: SimNamedEvent) {
        if let Some(lua) = self.lua.as_mut() {
            lua.queue_named(event);
        }
    }

    /// Publishes the offline ALife summary to Lua (`gwe.alife.*`). Called once
    /// per combat perception tick so `gwe.alife.squads()` is fresh for every
    /// `sim_tick` / named event handler.
    pub(crate) fn combat_publish_alife(&mut self) {
        let Some(view) = self.alife.as_ref().map(|a| a.lua_view()) else {
            return;
        };
        if let Some(lua) = self.lua.as_mut() {
            lua.publish_alife(&view);
        }
    }

    // ---- hooks called from the tick phases in `sim.rs` ----------------------

    /// Combat velocity override for agent `i` (dead = stand still, healing =
    /// retreat away from the attacker, `ACT_CLOSE_DISTANCE` = walk towards the
    /// target). Returns `current` when no combat steering applies.
    pub(crate) fn combat_velocity(&self, i: usize, current: Vec3) -> Vec3 {
        if !self.combat.enabled {
            return current;
        }
        let agents = &self.agents;
        Self::steer_combat(
            &agents[i].combat, self.brains.brain(i), self.tick, self.dt, i, current, agents.len(),
            |slot| Self::combat_position(&self.world, agents[slot].entity),
            |slot| agents.get(slot).is_some_and(|a| a.combat.alive),
        )
    }

    /// The scalar path reads live ECS data. Workers use the equivalent
    /// per-tick scan so that no other agent's mutable slot is borrowed.
    #[inline]
    pub(super) fn steer_combat(
        c: &AgentCombat,
        brain: Option<&AgentBrain>,
        tick: u64,
        dt: f32,
        i: usize,
        current: Vec3,
        n: usize,
        position: impl Fn(usize) -> Vec3,
        alive: impl Fn(usize) -> bool,
    ) -> Vec3 {
        if !c.alive || c.extra.downed {
            return Vec3::ZERO;
        }
        // Wave 18C: panic (low hp / heavy hit) — flee from the last attacker.
        if c.panic && tick < c.panic_until_tick {
            if let Some(att) = c.last_attacker {
                let a = att as usize;
                if alive(a) {
                    let own = position(i);
                    let ap = position(a);
                    let dx = own.x - ap.x;
                    let dz = own.z - ap.z;
                    let d = (dx * dx + dz * dz).sqrt();
                    if d > 1e-3 {
                        let s = WALK_SPEED / d;
                        return Vec3::new(dx * s, 0.0, dz * s);
                    }
                }
            }
            let side = if (i & 1) == 0 { WALK_SPEED } else { -WALK_SPEED };
            return Vec3::new(side, 0.0, 0.0);
        }
        if let Some(maneuver) = c.maneuver.filter(|m| {
            (tick < m.deadline || tick < c.cover_until_tick)
                && alive(m.threat as usize)
                && m.support.is_none_or(|slot| alive(slot as usize))
        }) {
            let delta = maneuver.next_position() - position(i);
            let planar = Vec3::new(delta.x, 0.0, delta.z);
            let distance = planar.length();
            return if distance <= maneuver.arrival_radius() {
                Vec3::ZERO
            } else {
                // Preserve the smaller turn tolerance when a tick is long enough
                // to cross the turn in a single step.
                let speed = if maneuver.pair.is_some() && maneuver.turns_left != 0 {
                    WALK_SPEED.min(distance / dt)
                } else {
                    WALK_SPEED
                };
                planar.normalize_or_zero() * speed
            };
        }
        if c.retreating {
            if let Some(att) = c.last_attacker {
                let a = att as usize;
                if alive(a) {
                    let own = position(i);
                    let ap = position(a);
                    let dx = own.x - ap.x;
                    let dz = own.z - ap.z;
                    let d = (dx * dx + dz * dz).sqrt();
                    if d > 1e-3 {
                        let s = WALK_SPEED / d;
                        return Vec3::new(dx * s, 0.0, dz * s);
                    }
                    let side = if (i & 1) == 0 { WALK_SPEED } else { -WALK_SPEED };
                    return Vec3::new(side, 0.0, 0.0);
                }
            }
            return Vec3::ZERO;
        }
        if let Some(t32) = c.target {
            let t = t32 as usize;
            if t < n {
                if let Some(step) = c.lane_step {
                    if step.tick == tick && step.target == t && step.side != 0
                        && alive(t) && tick >= c.suppressed_until
                    {
                        return Vec3::new(-step.toward.z, 0., step.toward.x)
                            * (step.side as f32 * step.speed);
                    }
                }
                if let Some(brain) = brain {
                    if !brain.dirty && brain.current_action() == Some(npc::ACT_CLOSE_DISTANCE) {
                        let own = position(i);
                        let tp = position(t);
                        let dx = tp.x - own.x;
                        let dz = tp.z - own.z;
                        let d = (dx * dx + dz * dz).sqrt();
                        if d > 0.25 {
                            let s = WALK_SPEED / d;
                            return Vec3::new(dx * s, 0.0, dz * s);
                        }
                        return Vec3::ZERO;
                    }
                }
            }
        }
        current
    }

    /// Combat hook of the commit phase: clears combat state when a goal completes.
    pub(crate) fn combat_on_goal_reached(&mut self, index: usize) {
        self.clear_combat_target(index);
        self.agents[index].combat.timed_action = NO_ACTION;
        self.agents[index].combat.retreating = false;
        if let Some(brain) = self.brains.brain_mut(index) {
            brain.ws.clear_fact(npc::F_ALERT);
            brain.ws.clear_fact(npc::F_IN_COMBAT);
            brain.ws.clear_fact(npc::F_OUT_OF_RANGE);
            brain.ws.clear_fact(npc::F_ENEMY_DEAD);
            brain.ws.set_num(npc::N_ENEMY_HP, 0.0);
        }
    }

    #[inline]
    fn sync_health_fact(brain: &mut AgentBrain, hp: f32, threshold: f32) {
        let healing = !brain.dirty && brain.has_plan() && brain.current_action() == Some(npc::ACT_HEAL);
        if !healing {
            brain.ws.set_num(npc::N_HP, hp);
        }
        if hp < threshold {
            if !brain.ws.get_fact(npc::F_LOW_HP) {
                brain.ws.set_fact(npc::F_LOW_HP);
                brain.ws.set_num(npc::N_HP, hp);
                if !healing {
                    brain.goal = None;
                    brain.mark_dirty();
                }
            }
        } else if !healing && brain.ws.get_fact(npc::F_LOW_HP) {
            brain.ws.clear_fact(npc::F_LOW_HP);
        }
    }

    // ---- perception (`sim/combat_sensors`) ----------------------------------

    #[cfg(test)]
    pub(super) fn combat_prepare_scan(&mut self) {
        self.gather_perception::<false>();
    }

    /// Keep a staggered search on the same health and position snapshot.
    /// No other slot observes these brain writes until the entire scan joins.
    fn gather_perception<const SYNC_FACTS: bool>(&mut self) {
        let _z = gwe_profiler::zone!("combat/scan_facts");
        self.combat.search.invalidate_grid();
        let threshold = self.combat.heal_threshold;
        let n = self.agents.len();
        let (agents, world) = (&self.agents, &self.world);
        let gather = |base: usize, pos: &mut [Vec3], alive: &mut [u8], brains: &mut [AgentBrain],
                      pending: &mut [u64]| {
            pending.fill(0);
            for (k, (p, live)) in pos.iter_mut().zip(alive).enumerate() {
                let agent = &agents[base + k];
                let entity = world.get_entity(agent.entity).ok();
                let position = entity.as_ref().and_then(|e| e.get::<Position>());
                *p = position.map_or(Vec3::ZERO, |p| Vec3::new(p.0.x, p.0.y, p.0.z));
                *live = agent.combat.alive as u8;
                if !pending.is_empty() && agent.combat.los_candidate.is_some() {
                    pending[k / 64] |= 1 << (k % 64);
                }
                if SYNC_FACTS && agent.combat.alive {
                    if let Some(brain) = brains.get_mut(k) {
                        // An absent ECS position clears the scan, but leaves N_DIST
                        // untouched, exactly as the standalone distance pass did.
                        if position.is_some() {
                            let dx = agent.point.x - p.x;
                            let dz = agent.point.z - p.z;
                            brain.ws.set_num(npc::N_DIST, (dx * dx + dz * dz).sqrt());
                        }
                        let hp = entity.as_ref().and_then(|e| e.get::<Agent>()).map_or(0.0, |a| a.hp);
                        Self::sync_health_fact(brain, hp, threshold);
                    }
                }
            }
        };
        let positions = &mut self.combat.pos[..n];
        let alive = &mut self.combat.scan_alive[..n];
        let brains = self.brains.brains_mut();
        let parallel = brains.len() >= n && crowd_parallel(n);
        // Packing amortizes over several volleys at 30k/50k. A 10k scan
        // does not recover the extra memory traffic on every tick.
        let pending = &mut self.combat.scan_pending;
        let packed = n >= 24_000 && parallel;
        if !packed {
            pending.clear();
        }
        if packed {
            pending.resize(n.div_ceil(64), 0);
            let blocks = &mut self.combat.listener_blocks;
            blocks.resize(n.div_ceil(CROWD_CHUNK) * (CROWD_CHUNK / 8), ListenerBlock::default());
            let lanes = positions.par_chunks_mut(CROWD_CHUNK).zip(alive.par_chunks_mut(CROWD_CHUNK))
                .zip(brains.par_chunks_mut(CROWD_CHUNK))
                .zip(blocks.par_chunks_mut(CROWD_CHUNK / 8))
                .zip(pending.par_chunks_mut(CROWD_CHUNK / 64))
                .enumerate();
            dispatch::timed_lanes(
                lanes,
                &mut self.dispatch_samples,
                dispatch::batch_names!("mt/sensor_scan"),
                |(chunk, ((((p, live), b), out), words))| {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/combat/scan_facts");
                    gather(chunk * CROWD_CHUNK, p, live, b, words);
                    for (dst, row) in out.iter_mut().zip(p.chunks_exact(8)) {
                        *dst = ListenerBlock::pack(row);
                    }
                },
            );
            blocks.truncate(n / 8);
        } else if parallel {
            self.combat.listener_blocks.clear();
            let lanes = positions.par_chunks_mut(CROWD_CHUNK).zip(alive.par_chunks_mut(CROWD_CHUNK))
                .zip(brains.par_chunks_mut(CROWD_CHUNK))
                .enumerate();
            dispatch::timed_lanes(
                lanes,
                &mut self.dispatch_samples,
                dispatch::batch_names!("mt/sensor_scan"),
                |(chunk, ((p, live), b))| {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/combat/scan_facts");
                    gather(chunk * CROWD_CHUNK, p, live, b, &mut []);
                },
            );
        } else {
            self.combat.listener_blocks.clear();
            gather(0, positions, alive, brains, &mut []);
        }
        self.combat.steering_alive[..n].copy_from_slice(alive);
    }

    /// Slot references are valid only during the referenced life. Retire
    /// incoming links synchronously, including deferred LOS/fire requests.
    pub(super) fn forget_combat_agent(&mut self, slot: usize) {
        self.combat.zone_weapons.remove(&slot);
        self.forget_squad_threats(slot);
        let id = slot as u32;
        for i in 0..self.agents.len() {
            if self.agents[i].combat.target == Some(id) {
                self.combat_drop_target(i, true);
                let state = &mut self.agents[i].combat;
                state.contact_checked_tick = 0;
                state.timed_action = NO_ACTION;
            }
            if self.agents[i].combat.maneuver.is_some_and(|m| m.threat == id || m.support == Some(id)) {
                self.combat_cancel_maneuver(i, tactics::FlankEnd::ParticipantRemoved);
            }
            let state = &mut self.agents[i].combat;
            if state.los_candidate == Some(id) {
                state.los_candidate = None;
                state.candidate_since_tick = 0;
            }
            if state.pressure_source == Some(id) {
                state.pressure_source = None;
                state.suppressed_until = 0;
            }
            if state.last_attacker == Some(id) {
                state.last_attacker = None;
            }
        }
        self.combat.acquire_reqs.clear();
        self.combat.fire_reqs.clear();
        self.combat.stale_reqs.clear();
        self.combat.events.retain(|&(entity, _)| entity != slot as u64);
    }

    fn zone_equipped_weapon(&self, slot: usize) -> Option<WeaponProfile> {
        self.combat.zone_weapons.get(&slot)
            .filter(|&&(generation, _)| generation == self.agents[slot].generation)
            .map(|&(_, weapon)| weapon)
            .or_else(|| self.alife_weapon_profile(slot))
    }

    fn zone_fire_range(&self, slot: usize, policy: ZonePolicy) -> f32 {
        policy.equipped_fire_range(
            self.zone_equipped_weapon(slot).unwrap_or_default(),
            self.combat.weapons[slot].range,
        )
    }

    fn clear_combat_target(&mut self, i: usize) {
        self.extra_release_finish(i);
        let state = &self.agents[i].combat;
        if state.maneuver.is_some_and(|m| m.support.is_some() || state.target == Some(m.threat)) {
            self.combat_cancel_maneuver(i, tactics::FlankEnd::TargetLost);
        }
        let state = &mut self.agents[i].combat;
        state.target = None;
        state.mutant_contact_until = 0;
        state.supporting_until = 0;
        if let Some(word) = self.combat.listener_slots.get_mut(i / 64) {
            *word |= 1 << (i % 64);
        }
        // Healing may clear the LOS candidate immediately after losing
        // the target. Reinsert conservatively and recheck on delivery.
        if let Some(word) = self.combat.hearing_slots.get_mut(i / 64) {
            *word |= 1 << (i % 64);
        }
    }

    /// Drops the current target, clears combat facts and optionally replans.
    pub(super) fn combat_drop_target(&mut self, i: usize, replan: bool) {
        self.clear_combat_target(i);
        if let Some(brain) = self.brains.brain_mut(i) {
            brain.ws.clear_fact(npc::F_ALERT);
            brain.ws.clear_fact(npc::F_IN_COMBAT);
            brain.ws.clear_fact(npc::F_OUT_OF_RANGE);
            brain.ws.set_num(npc::N_ENEMY_HP, 0.0);
            if replan {
                brain.goal = None;
                brain.mark_dirty();
            }
        }
    }

    // ---- wave 18C: reactions (panic, squad alert, hearing, cover) -----------

    /// Panics on low hp or on a heavy single hit (see [`COMBAT_PANIC_HP`] /
    /// [`COMBAT_PANIC_HIT_DAMAGE`]): the agent gives up its target and flees
    /// for up to [`COMBAT_PANIC_HOLD_SECS`] (velocity override in
    /// [`Self::combat_velocity`]).
    fn combat_maybe_panic(&mut self, victim: usize, hp_before: f32, hp: f32, tick: u64) {
        if !self.agents[victim].combat.alive {
            return;
        }
        let full = self.combat.timing.panic_ticks;
        let wounded = self.combat.heal_threshold.max(COMBAT_PANIC_HP);
        // Briefly flinch on a heavy hit while fit. Crossing the wound
        // threshold escalates once, without restarting on each later hit.
        if self.combat_is_panicking(victim) {
            if hp_before > wounded && hp <= wounded {
                self.agents[victim].combat.panic_until_tick = tick.saturating_add(full);
            }
            return;
        }
        let damage = hp_before - hp;
        if hp > COMBAT_PANIC_HP && damage < COMBAT_PANIC_HIT_DAMAGE {
            return;
        }
        let hold = if hp > wounded { self.combat.timing.shock_ticks } else { full };
        self.combat_cancel_maneuver(victim, tactics::FlankEnd::Panic);
        {
            let c = &mut self.agents[victim].combat;
            c.panic = true;
            c.panic_until_tick = tick.saturating_add(hold);
        }
        self.combat.panics += 1;
        if !self.combat_is_healing(victim) {
            self.combat_drop_target(victim, true);
        }
    }

    /// A hit/kill on `victim` alerts the squad: every living ally within
    /// [`COMBAT_SQUAD_ALERT_RADIUS`] without a target acquires `attacker`, and
    /// one `SquadAlert` event is queued for Lua. Allies are the members bound
    /// to the same ALife squad when the victim has one (`--alife --combat`),
    /// otherwise the agents of the same synthetic team. At most
    /// [`COMBAT_ALERT_BUDGET`] alerts are processed per tick.
    fn combat_squad_alert(
        &mut self,
        attacker: usize,
        victim: usize,
        tick: u64,
        counters: &mut TickCounters,
    ) {
        let n = self.agents.len();
        if self.combat.alert_budget == 0 || victim >= n || attacker >= n {
            return;
        }
        let pos = self.combat.pos[victim];
        let r2 = COMBAT_SQUAD_ALERT_RADIUS * COMBAT_SQUAD_ALERT_RADIUS;
        let squad = self.agents[victim].squad;
        let team = self.agents[victim].combat.team;
        let shared_memory = squad.is_some() && self.zone_combat().is_some();
        let _zone = gwe_profiler::zone!("combat/squad_alert");
        let mut alerted = 0u32;
        let mut listeners = ListenerScan::opponents(self.agents[attacker].combat.team);
        while let Some(j) = listeners.next_candidate::<true>(&self.combat, n, pos, r2) {
            if j == victim || j == attacker {
                continue;
            }
            {
                let cj = &self.agents[j].combat;
                if !cj.alive || cj.target.is_some() {
                    continue;
                }
                let ally = match squad {
                    Some(s) => self.agents[j].squad == Some(s),
                    None => self.agents[j].squad.is_none() && cj.team == team,
                };
                if !ally {
                    continue;
                }
            }
            // Plan 72/S1: a squad member is only alerted against a hostile
            // attacker — friendly fire never turns an ally into a target.
            if !self.combat_hostile(j, attacker) {
                continue;
            }
            if self.combat_is_healing(j) || self.combat_is_panicking(j) {
                continue;
            }
            if self.combat_pos_dist(j, attacker) > self.combat.weapons[j].range {
                continue;
            }
            self.combat.alert_budget -= 1;
            if !shared_memory {
                self.combat_acquire(j, attacker, tick, counters);
            }
            alerted += 1;
            if self.combat.alert_budget == 0 {
                break;
            }
        }
        if alerted == 0 {
            return;
        }
        self.combat.squad_alerts += 1;
        self.combat_emit_named(SimNamedEvent::SquadAlert {
            squad: squad.unwrap_or(0),
            members: alerted,
            x: pos.x,
            y: pos.y,
            z: pos.z,
        });
    }

    /// One gunshot noise event (`hear`): enemies within [`COMBAT_HEAR_RADIUS`]
    /// without a target consider an in-range shooter for LOS (they
    /// still have to see it), and a `Hear` event is queued for Lua. At most
    /// [`COMBAT_HEAR_BUDGET`] noise events are processed per tick.
    fn combat_noise(&mut self, shooter: usize, ranges: &[u64]) {
        let n = self.agents.len();
        if self.combat.hear_budget == 0 || shooter >= n {
            return;
        }
        self.combat.hear_budget -= 1;
        self.combat.hear += 1;
        let tick = self.tick;
        let pos = self.combat.pos[shooter];
        self.report_escort_noise(shooter, pos, COMBAT_HEAR_RADIUS);
        let _zone = gwe_profiler::zone!("combat/noise");
        let mut listeners = ListenerScan::opponents(self.agents[shooter].combat.team);
        while let Some(j) = listeners.next_audible(&self.combat, n, pos, ranges) {
            if j == shooter {
                continue;
            }
            let cj = &self.agents[j].combat;
            if cj.alive
                && cj.target.is_none()
                && cj.los_candidate.is_none()
                && self.combat_hostile(j, shooter)
            {
                // Keep distant shots audible without displacing a local sight query.
                let shared_memory = self.agents[j].squad.is_some() && self.zone_combat().is_some();
                if shared_memory {
                    self.remember_squad_threat(j, shooter, pos, memory::ThreatSource::Hearing, tick);
                }
                // A direct listener still gets its own normal sight check.
                // Sharing the sound must not stall local acquisition or keep
                // scanning this listener for every shot in the same volley.
                if self.combat_pos_dist(j, shooter) <= self.combat.weapons[j].range {
                    self.agents[j].combat.los_candidate = Some(shooter as u32);
                    self.agents[j].combat.candidate_since_tick = tick;
                    // Only a claimed LOS slot excludes later shots. Hearing
                    // a distant gun must not hide a nearer one this tick.
                    if let Some(word) = self.combat.hearing_slots.get_mut(j / 64) {
                        *word &= !(1 << (j % 64));
                    }
                }
                // The agent heard this shot: the logic layer's `HeardRecent`
                // (`on_signal`) rules read the tick from its scheme runtime.
                if let Some(rt) = self.scheme_rt.get_mut(j) {
                    rt.last_heard_tick = tick;
                }
            }
        }
        self.combat_emit_named(SimNamedEvent::Hear {
            source: shooter as u32,
            radius: COMBAT_HEAR_RADIUS,
            x: pos.x,
            y: pos.y,
            z: pos.z,
        });
    }

    /// Sets `target` of `i` to `t`, syncs the GOAP facts and schedules a replan.
    ///
    /// Plan 72/S1: the single gate of every acquisition path (target search,
    /// squad alert, damage reaction) — a non-hostile agent
    /// ([`Self::combat_hostile`]) is never taken as a target and the call is a
    /// no-op.
    fn combat_acquire(&mut self, i: usize, t: usize, tick: u64, counters: &mut TickCounters) {
        if self.agent_is_dog(i) || self.agents[i].combat.extra.downed || !self.combat_hostile(i, t) {
            return;
        }
        self.combat_acquire_contact(i, t, tick, counters);
    }

    fn combat_acquire_sight(&mut self, i: usize, t: usize, tick: u64, counters: &mut TickCounters) {
        self.remember_squad_threat(i, t, self.combat.pos[t], memory::ThreatSource::Sight, tick);
        self.combat_acquire(i, t, tick, counters);
    }

    fn combat_acquire_contact(&mut self, i: usize, t: usize, tick: u64, counters: &mut TickCounters) {
        if !self.extra_claim_finish(i, t, tick) {
            self.agents[i].combat.los_candidate = None;
            return;
        }
        if self.agents[i].combat.target != Some(t as u32) {
            self.extra_release_finish(i);
        }
        #[cfg(test)]
        if let Some(record) = self.combat.tactics_metrics.as_mut().and_then(|m| m.first_contact.get_mut(i)) {
            record.0.get_or_insert(tick);
        }
        let coordinated = self.zone_combat().is_some();
        let state = &mut self.agents[i].combat;
        let target = Some(t as u32);
        if coordinated && state.target != target {
            state.supporting_until = 0;
        }
        if state.maneuver.is_some_and(|m| {
            target != Some(m.threat) && (m.support.is_some() || state.target == Some(m.threat))
        }) {
            self.combat_cancel_maneuver(i, tactics::FlankEnd::TargetChanged);
        }
        let state = &mut self.agents[i].combat;
        state.target = target;
        state.los_candidate = None;
        // Never restart weapon cooldown on enemy acquisition.
        self.agents[i].combat.aim_since = tick;
        let wpn = self.combat.weapons[i];
        let dist = self.combat_pos_dist(i, t);
        let out = dist > Self::extra_finish_range(&self.combat, &self.agents[t].combat, wpn.range);
        let t_hp = self.combat_hp(t);
        let ammo = self.agents[i].combat.ammo as f32;
        let hp = self.combat_hp(i);
        if let Some(brain) = self.brains.brain_mut(i) {
            brain.ws.set_fact(npc::F_ALERT);
            brain.ws.set_num(npc::N_ENEMY_HP, t_hp);
            brain.ws.set_num(npc::N_AMMO, ammo);
            brain.ws.set_num(npc::N_HP, hp);
            brain.ws.set_fact_to(npc::F_OUT_OF_RANGE, out);
            // Drop the running goal so the selector can pick the highest-priority one.
            brain.goal = None;
            brain.mark_dirty();
        }
        counters.alerts += 1;
    }

    // Reuse the stock domain's unambiguous in-range plan on acquisition
    // and after interruption. Never bypass healing, panic or explicit goals.
    fn combat_reactions(&mut self, tick: u64) {
        let _zone = gwe_profiler::zone!("combat/reactions");
        let mut reactions = std::mem::take(&mut self.combat.reaction_slots);
        let agents = &self.agents;
        let brains = &self.brains;
        let pos = &self.combat.pos;
        let weapons = &self.combat.weapons;
        let now = self.tick;
        let world = &self.world;
        // Only the shooter's own plan changes below. No reaction observes
        // another plan, so validate against one snapshot while indexing
        // tactical reservations, without a second parallel dispatch.
        let prepare = |i: usize, target: u32| {
            let brain = brains.brain(i)?;
            let c = &agents[i].combat;
            let t = target as usize;
            if !brain.dirty
                || brain.goal.is_some_and(|g| g != npc::GOAL_COMBAT)
                || !c.alive
                || agents[i].removed
                || (c.panic && now < c.panic_until_tick)
                || !brains.tier(i).is_some_and(|tier| tier != Tier::Offline)
                || !brain.ws.get_fact(npc::F_ALERT)
                || brain.ws.get_fact(npc::F_LOW_HP)
                || brain.ws.get_fact(npc::F_ENEMY_DEAD)
                || brain.ws.get_fact(npc::F_OUT_OF_RANGE)
                || !Self::agents_target_hostile(agents, i, t, tick)
                || !agents[t].combat.alive
                || Self::scan_distance(pos, i, t) > weapons[i].range
            {
                return None;
            }
            let hp = world.get::<Agent>(agents[t].entity)?.hp;
            let rounds = (hp / npc::FIRE_DAMAGE).ceil();
            (1.0..=COMBAT_MAGAZINE as f32).contains(&rounds)
                .then_some(Reaction { slot: i, hp, rounds: rounds as u32 })
        };
        tactics::index_reservations(
            agents,
            tick,
            &mut self.combat.tactical_slots,
            &mut reactions,
            prepare,
        );
        let _apply = gwe_profiler::zone!("combat/reactions/apply");
        for &Reaction { slot: i, hp: t_hp, rounds } in reactions.iter().flatten() {
            let ammo = agents[i].combat.ammo;
            let brain = self.brains.brain_mut(i).unwrap();
            brain.ws.set_num(npc::N_ENEMY_HP, t_hp);
            brain.ws.set_num(npc::N_AMMO, ammo as f32);
            brain.mark_dirty();
            brain.goal = Some(npc::GOAL_COMBAT);
            if !brain.ws.get_fact(npc::F_IN_COMBAT) {
                brain.plan.push(npc::ACT_ENGAGE);
            }
            for shot in 0..rounds {
                if shot == ammo {
                    brain.plan.push(npc::ACT_RELOAD);
                }
                brain.plan.push(npc::ACT_FIRE);
            }
            brain.plan.push(npc::ACT_FINISH_COMBAT);
            brain.dirty = false;
        }
        self.combat.reaction_slots = reactions;
    }

    /// Perception phase: fact sync, staggered target validation/scan, budgeted LOS.
    pub(crate) fn combat_sensors(&mut self, tick: u64, counters: &mut TickCounters) {
        let n = self.agents.len();
        if n == 0 {
            return;
        }
        let (search, fire) = ray_limits(n);
        self.combat.los_budget = search + fire;
        self.combat.los_acquire_quota = search;
        self.combat.los_fire_reserve = fire;
        let cold = (tick < 2 && self.slow_ticks.collect_joins()).then(std::time::Instant::now);
        let stamp = || cold.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
        self.gather_perception::<true>();
        let facts = stamp();
        self.prune_squad_threats(tick);
        let threats = stamp();
        self.combat.alert_budget = COMBAT_ALERT_BUDGET;
        self.combat.mutant_support_rays_left = COMBAT_ALERT_BUDGET;
        self.combat.hear_budget = COMBAT_HEAR_BUDGET;

        let sense_zone = gwe_profiler::zone!("combat/search");
        // 2) staggered sensing (plan 58, C2): queue the current target for a
        //    cheap stale-contact validation, or look for a new candidate.
        let mut stale = std::mem::take(&mut self.combat.stale_reqs);
        stale.clear();
        let slot = (tick as usize) % COMBAT_SENSE_STRIDE;
        let offset = ((tick as usize / COMBAT_SENSE_STRIDE).wrapping_mul(41)) % n;
        let sense_sq = COMBAT_SENSE_RANGE * COMBAT_SENSE_RANGE;
        self.combat.search.queries.clear();
        for i in sense_order(n, offset, slot) {
            if self.combat.scan_alive[i] == 0 {
                continue;
            }
            if self.agents[i].combat.target.is_some() {
                // Target validation goes through the stale-contact queue with
                // its own check quota (oldest checked contact first).
                stale.push((self.agents[i].combat.contact_checked_tick, i as u32));
            } else if self.agents[i].combat.los_candidate.is_none()
                && !self.combat_is_healing(i)
                && self.has_hostile_alive(i)
            {
                self.combat.search.queries.push((i, None));
            }
        }
        let selected = stamp();
        let queries = self.combat.search.queries.len();
        // Prebuild only for measured cold scans, using solve's exact threshold.
        if cold.is_some() && queries >= 8 {
            self.combat.search.ensure_grid(&self.combat.pos, &self.combat.scan_alive);
        }
        let grid = stamp();
        self.combat
            .search
            .solve(&self.agents, &self.combat.pos, &self.combat.scan_alive);
        {
            let _zone = gwe_profiler::zone!("combat/search/commit");
            for &(i, best) in &self.combat.search.queries {
                self.agents[i].combat.los_candidate = best;
                if best.is_some() {
                    self.agents[i].combat.candidate_since_tick = tick;
                    if let Some(word) = self.combat.scan_pending.get_mut(i / 64) {
                        *word |= 1 << (i % 64);
                    }
                }
            }
        }

        drop(sense_zone);
        let search = stamp();
        let stale_zone = gwe_profiler::zone!("combat/stale");
        // 2a) stale-contact queue: cheap target validation (alive, team,
        //     distance, facts), oldest contact first, bounded by its own quota.
        self.combat_process_stale_queue(tick, &mut stale, counters);
        self.combat.stale_reqs = stale;

        drop(stale_zone);
        let stale = stamp();
        let queue_zone = gwe_profiler::zone!("combat/queue");
        // 3) target-search queue (plan 58, C2): pending candidates, oldest
        //    first, bounded by the search quota; unused rays stay for fire.
        let mut acq = std::mem::take(&mut self.combat.acquire_reqs);
        acq.clear();
        let agents = &self.agents;
        let brains = &self.brains;
        let alive = &self.combat.scan_alive;
        let positions = &self.combat.pos;
        let check = |i: usize| {
            let Some(c32) = agents[i].combat.los_candidate else {
                return CandidateCheck::Empty;
            };
            let t = c32 as usize;
            if alive[i] == 0 || t >= n || alive[t] == 0
                || !Self::agents_hostile(agents, i, t)
                || brains.brain(i).is_some_and(|b| {
                    !b.dirty && b.has_plan() && b.current_action() == Some(npc::ACT_HEAL)
                })
            {
                return CandidateCheck::Drop;
            }
            let a = positions[i];
            let b = positions[t];
            let dx = b.x - a.x;
            let dy = b.y - a.y;
            let dz = b.z - a.z;
            if dx * dx + dy * dy + dz * dz > sense_sq * 1.1025 {
                CandidateCheck::Drop
            } else {
                CandidateCheck::Queue(agents[i].combat.candidate_since_tick)
            }
        };
        let budget_after_reserve = self
            .combat
            .los_budget
            .saturating_sub(self.combat.los_fire_reserve);
        let quota = self.combat.los_acquire_quota.min(budget_after_reserve);
        let pending = &self.combat.scan_pending;
        let chunks = &mut self.combat.los_chunks;
        chunks.resize_with(n.div_ceil(LOS_CHUNK), LosChunk::default);
        let collect = |(chunk, out): (usize, &mut LosChunk)| {
            let start = chunk * LOS_CHUNK;
            let end = (start + LOS_CHUNK).min(n);
            if pending.is_empty() {
                out.collect(start..end, quota, check);
            } else {
                const { assert!(LOS_CHUNK % 64 == 0 && CROWD_CHUNK % 64 == 0) };
                let words = &pending[start / 64..end.div_ceil(64)];
                out.collect(pending_ids(words, start), quota, check);
            }
        };
        if crowd_parallel(n) {
            dispatch::for_each_lane(chunks.par_iter_mut().enumerate(), |item| {
                let _z = gwe_profiler::tracy_zone!(rayon, "worker/combat/queue");
                collect(item);
            });
        } else {
            chunks.iter_mut().enumerate().for_each(collect);
        }
        let mut requests = 0;
        for chunk in chunks {
            for &i in &chunk.drop_slots {
                let c = &mut self.agents[i as usize].combat;
                c.los_candidate = None;
                c.candidate_since_tick = 0;
            }
            requests += chunk.total;
            acq.extend_from_slice(&chunk.pending);
        }
        prioritize(&mut acq, quota);
        let used = acq.len().min(quota);
        self.combat.los_requests_acquire += requests as u64;
        self.combat.los_granted_acquire += used as u64;
        self.combat.los_rejected_acquire += (requests - used) as u64;
        drop(queue_zone);
        let queue = stamp();
        let acquire_zone = gwe_profiler::zone!("combat/acquire");
        // Validated sources are unique and acquisition changes only its own
        // source. Cast the granted prefix against the same physics snapshot,
        // then commit in priority order. Fire still checks a fresh ray after
        // all preceding shots and their damage have taken effect.
        let mut hits = [(u32::MAX, (false, false)); MAX_SEARCH];
        let granted = &acq[..used];
        if !self.combat.squad_threats.is_empty() {
            for (hit, &(_, slot)) in hits.iter_mut().zip(granted) {
                // Leave alternate sensing rounds available for the nearest contact.
                if (tick / COMBAT_SENSE_STRIDE as u64 + u64::from(slot)) % 2 == 0 {
                    if let Some(target) = self.remembered_squad_candidate(slot as usize, tick) {
                        hit.0 = target;
                    }
                }
            }
        }
        let agents = &self.agents;
        let physics = &self.physics;
        let cast = |out: &mut (u32, (bool, bool)), &(_, i): &(u64, u32)| {
            let i = i as usize;
            let t = if out.0 == u32::MAX {
                agents[i].combat.los_candidate.expect("validated candidate")
            } else {
                out.0
            };
            *out = (t, combat_ray(physics, positions[i], positions[t as usize]));
        };
        if used >= 64 && crowd_parallel(n) && rayon::current_num_threads() >= 8 {
            // Rays against the same snapshot are independent. Bound each
            // lane even when the last few rays hit complex static geometry.
            let lanes = hits[..used].par_chunks_mut(4).zip(granted.par_chunks(4));
            dispatch::timed_lanes(
                lanes,
                &mut self.dispatch_samples,
                dispatch::batch_names!("mt/sensor_los"),
                |(dest, requests)| {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/combat/los");
                    for (out, req) in dest.iter_mut().zip(requests) {
                        cast(out, req);
                    }
                },
            );
        } else if used >= 16 && crowd_parallel(n) {
            hits[..used]
                .par_iter_mut()
                .zip(granted)
                .with_min_len(4)
                .for_each_init(
                    || gwe_profiler::tracy_zone!(rayon, "worker/combat/los"),
                    |_, (out, req)| cast(out, req),
                );
        } else {
            for (out, req) in hits.iter_mut().zip(granted) {
                cast(out, req);
            }
        }
        #[cfg(test)]
        if let Some(metrics) = &mut self.combat.tactics_metrics {
            metrics.acquire_wait.extend(granted.iter().map(|&(since, _)| tick.saturating_sub(since)));
        }
        // A wall in front of the nearest hostile must not hide an exposed
        // neighbour indefinitely. Only spend unused search rays, never the
        // fire reserve. Preserve the order of the primary requests.
        // Each blocked source can spend at most three more rays in a
        // crowd. Reserve the worst case for a prefix, then give any saved
        // rays to the serial tail. No speculative queries beyond quota.
        let rays = stamp();
        let mut alternate = std::mem::take(&mut self.combat.alternate_los);
        alternate.clear();
        let capacity = (quota - used) / 3;
        if capacity >= 16 && used >= 16 && crowd_parallel(n) {
            for (&(_, i), &(t, (_, blocked))) in granted.iter().zip(&hits) {
                if blocked {
                    alternate.push(AlternateLos {
                        source: i as usize,
                        excluded: t,
                        ..Default::default()
                    });
                    if alternate.len() == capacity {
                        break;
                    }
                }
            }
            if alternate.len() < 16 {
                alternate.clear();
            } else {
                let _zone = gwe_profiler::zone!("combat/alternate");
                let nearest = self.combat.search.alternatives(positions, alive);
                let weapons = &self.combat.weapons;
                dispatch::for_each_lane(alternate.par_chunks_mut(4), |lane| {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/combat/alternate");
                    for entry in lane {
                        let i = entry.source;
                        let options = nearest(agents, i, entry.excluded);
                        for (out, next) in entry.rays.iter_mut().zip(options.into_iter().flatten()) {
                            let j = next as usize;
                            if Self::scan_distance(positions, i, j) > weapons[i].range {
                                break;
                            }
                            let ray = combat_ray(physics, positions[i], positions[j]);
                            *out = Some((next, ray));
                            if !ray.1 {
                                break;
                            }
                        }
                    }
                });
            }
        }
        let alternatives = stamp();
        let mut prepared = alternate.iter();
        let mut extra = 0;
        for (&(_, i), (t, hit)) in granted.iter().zip(hits) {
            let i = i as usize;
            if record_los(hit, counters) {
                self.combat_acquire_sight(i, t as usize, tick, counters);
                continue;
            }
            self.agents[i].combat.los_candidate = None;
            self.agents[i].combat.candidate_since_tick = 0;
            if used + extra >= quota { continue; }
            if let Some(entry) = prepared.next() {
                debug_assert_eq!((entry.source, entry.excluded), (i, t));
                for (next, ray) in entry.rays.into_iter().flatten() {
                    extra += 1;
                    if record_los(ray, counters) {
                        self.combat_acquire_sight(i, next as usize, tick, counters);
                        break;
                    }
                }
                continue;
            }
            let alternatives = self.combat.search.alternatives(
                &self.combat.pos, &self.combat.scan_alive,
            )(&self.agents, i, t);
            for next in alternatives.into_iter().flatten() {
                if used + extra >= quota { break; }
                let j = next as usize;
                if self.combat_pos_dist(i, j) > self.combat.weapons[i].range { break; }
                extra += 1;
                if record_los(combat_ray(&self.physics, self.combat.pos[i], self.combat.pos[j]), counters) {
                    self.combat_acquire_sight(i, j, tick, counters);
                    break;
                }
            }
        }
        self.combat.los_requests_acquire += extra as u64;
        self.combat.los_granted_acquire += extra as u64;
        self.combat.los_budget = self.combat.los_budget.saturating_sub(used + extra);
        drop(acquire_zone);
        self.combat.alternate_los = alternate;
        self.combat.acquire_reqs = acq;
        // Wave 18C: refresh the ALife snapshot behind `gwe.alife.*` for Lua.
        self.combat_publish_alife();
        if cold.is_some() {
            let end = stamp();
            self.slow_ticks.sensors.push(format!(
                "tick={} queries={queries} primary={used} extra={extra} facts_ms={facts:.4} threats_ms={:.4} select_ms={:.4} grid_ms={:.4} search_commit_ms={:.4} stale_ms={:.4} queue_ms={:.4} primary_ms={:.4} alternate_ms={:.4} apply_publish_ms={:.4}",
                tick + 1, threats - facts, selected - threats, grid - selected, search - grid, stale - search,
                queue - stale, rays - queue, alternatives - rays, end - alternatives,
            ));
        }
    }

    /// Processes the stale-contact queue with its own per-tick quota (plan 58,
    /// C2; plan 67, W2): the oldest contact validation first, deterministic
    /// index tie-break. The age marks restored from the snapshot
    /// (`contact_checked_tick`) drive this priority exactly as in the
    /// continuous run.
    fn combat_process_stale_queue(
        &mut self,
        tick: u64,
        stale: &mut [(u64, u32)],
        counters: &mut TickCounters,
    ) {
        let stale_quota = self.combat.stale_check_quota;
        prioritize(stale, stale_quota);
        let mut checked = 0usize;
        for &(_checked_at, iu) in stale.iter() {
            let i = iu as usize;
            if checked >= stale_quota {
                self.combat.stale_deferred += 1;
                continue;
            }
            checked += 1;
            self.combat.stale_checked += 1;
            self.agents[i].combat.contact_checked_tick = tick;
            self.combat_refresh_target_contact(i, counters);
        }
    }

    /// Stale-contact validation of agent `i`'s current target (plan 58, C2:
    /// own cheap queue, no raycasts): alive, team, distance and fact sync,
    /// replanning when the target enters/leaves weapon range.
    fn combat_refresh_target_contact(&mut self, i: usize, counters: &mut TickCounters) {
        let _ = counters;
        if self.combat_expire_mutant_contact(i, self.tick) {
            return;
        }
        let n = self.agents.len();
        let Some(t32) = self.agents[i].combat.target else {
            return;
        };
        let t = t32 as usize;
        let mut lose_range = COMBAT_SENSE_RANGE * 1.2;
        if self.agents.get(t).is_some_and(|target| target.combat.extra.downed) {
            if let Some(policy) = self.combat.zone_policy.filter(ZonePolicy::extra_active) {
                lose_range = policy.finish_distances.into_iter().fold(lose_range, f32::max);
            }
        }
        let lose_sq = lose_range * lose_range;
        let valid = t < n
            && self.combat.scan_alive[t] != 0
            && Self::agents_target_hostile(&self.agents, i, t, self.tick);
        let d2 = if valid {
            let a = self.combat.pos[i];
            let b = self.combat.pos[t];
            let dx = b.x - a.x;
            let dy = b.y - a.y;
            let dz = b.z - a.z;
            dx * dx + dy * dy + dz * dz
        } else {
            f32::INFINITY
        };
        if !valid || d2 > lose_sq {
            self.combat_drop_target(i, true);
            self.combat.replan_other += 1;
            return;
        }
        if !self.extra_claim_finish(i, t, self.tick) {
            self.combat_drop_target(i, true);
            return;
        }
        let dist = d2.sqrt();
        let wpn = self.combat.weapons[i];
        let out = dist > Self::extra_finish_range(&self.combat, &self.agents[t].combat, wpn.range);
        let t_hp = self.combat_hp(t);
        let ammo = self.agents[i].combat.ammo as f32;
        let hp = self.combat_hp(i);
        let healing = self.combat_is_healing(i);
        let mut replan = false;
        if let Some(brain) = self.brains.brain_mut(i) {
            let was_out = brain.ws.get_fact(npc::F_OUT_OF_RANGE);
            brain.ws.set_fact(npc::F_ALERT);
            brain.ws.set_num(npc::N_ENEMY_HP, t_hp);
            brain.ws.set_num(npc::N_AMMO, ammo);
            if !healing {
                brain.ws.set_num(npc::N_HP, hp);
            }
            brain.ws.set_fact_to(npc::F_OUT_OF_RANGE, out);
            if out != was_out && !brain.dirty && !healing {
                replan = true;
            }
        }
        if replan {
            if let Some(brain) = self.brains.brain_mut(i) {
                brain.mark_dirty();
            }
            self.combat.replan_other += 1;
        }
    }

    // ---- combat executor (`sim/combat_fire`) --------------------------------

    /// Handles damage dealt to `t` by `i` (`hp_before -> hp_after`).
    pub(crate) fn combat_on_damaged(
        &mut self,
        i: usize,
        t: usize,
        hp_before: f32,
        hp_after: f32,
        tick: u64,
        counters: &mut TickCounters,
    ) {
        let dog_support = if self.agent_is_dog(i) {
            self.remember_squad_damage(t, i, self.combat_ecs_pos(i), tick);
            self.combat_note_mutant_attack(i, t, tick, counters)
        } else {
            false
        };
        self.extra_alert_zombies(i, t, tick, counters);
        if hp_after <= 0.0 {
            // Wave 18C: a killed member alerts its squad before it dies.
            if !dog_support {
                self.combat_squad_alert(i, t, tick, counters);
            }
            self.combat_kill(t, i, counters);
            return;
        }
        let threshold = self.combat.heal_threshold;
        if hp_before >= threshold && hp_after < threshold {
            counters.wounds += 1;
        }
        self.agents[t].combat.last_damaged_tick = tick;
        // Plan 72/S1, 70/B2: the hit is attributed whoever made it. An ally
        // (friendly fire) lands in `last_attacker` as well, but never becomes
        // a target — see the hostility check below and `combat_hostile`.
        self.agents[t].combat.last_attacker = Some(i as u32);
        if self.agents[t].combat.target.is_some_and(|target| {
            target as usize != i && self.agents[target as usize].combat.extra.downed
        }) && self.combat_hostile(t, i) {
            self.combat_drop_target(t, true);
        }
        // Wave 18C: panic on low hp / heavy hit, then the squad alarm.
        self.combat_maybe_panic(t, hp_before, hp_after, tick);
        if !dog_support {
            self.combat_squad_alert(i, t, tick, counters);
        }
        let healing = self.combat_is_healing(t);
        let shared_memory = self.agents[t].squad.is_some() && self.zone_combat().is_some();
        if self.agents[t].combat.target.is_none() && !dog_support && !healing
            && !shared_memory && self.combat_hostile(t, i)
        {
            // Taking damage reveals a hostile attacker; friendly fire is only
            // attributed in `last_attacker` (plan 72/S1).
            self.combat_acquire(t, i, tick, counters);
        } else if let Some(brain) = self.brains.brain_mut(t) {
            if !healing {
                brain.ws.set_num(npc::N_HP, hp_after);
                if hp_after < threshold && !brain.ws.get_fact(npc::F_LOW_HP) {
                    brain.ws.set_fact(npc::F_LOW_HP);
                    brain.ws.set_num(npc::N_HP, hp_after);
                    brain.goal = None;
                    brain.mark_dirty();
                }
            }
        }
    }

    /// Kills agent `victim`: cleared for planning/navigation/movement/reports.
    pub(crate) fn combat_kill(&mut self, victim: usize, killer: usize, counters: &mut TickCounters) {
        if !self.agents[victim].combat.alive {
            return;
        }
        if let Some(deaths) = self.offline_deaths.as_mut() {
            let agent = &self.agents[victim];
            deaths.push((agent.id, agent.generation));
        }
        if self.agent_is_dog(victim) {
            self.combat_revoke_mutant_contacts(victim);
        }
        self.extra_release_finish(victim);
        self.forget_squad_threats(victim);
        let entity = self.agents[victim].entity;
        self.combat_cancel_maneuver(victim, tactics::FlankEnd::Death);
        {
            let a = &mut self.agents[victim].combat;
            a.alive = false;
            a.extra.clear_wound();
            self.combat.steering_alive[victim] = 0;
            a.death_tick = self.tick;
            let team = a.team as usize;
            if team < 2 {
                self.combat.alive_counts[team] = self.combat.alive_counts[team].saturating_sub(1);
            }
            a.target = None;
            a.mutant_contact_until = 0;
            a.los_candidate = None;
            a.retreating = false;
            a.last_attacker = None;
            a.timed_action = NO_ACTION;
            a.panic = false;
            a.cover_side = 0;
            a.zone_retry = None;
            a.supporting_until = 0;
            a.suppressed_until = 0;
            a.pressure_source = None;
        }
        // Plan 72/S1: a dead agent is no longer hostile to the player and the
        // next life (respawn) starts `Neutral`.
        self.agents[victim].attitude = attitude::AttitudeState::neutral();
        // Plan 101A/E1: death releases the ALife member binding immediately
        // (the dead slot is not a live binding; no stale generation remains).
        self.release_alife_binding(victim);
        {
            let agent = &mut self.agents[victim];
            agent.moving = false;
            agent.stuck_ticks = 0;
            agent.idle_ticks = 0;
            agent.path.clear();
            agent.path_cursor = 0;
            agent.dest_node = None;
            agent.nav_pending = false;
            agent.nav_ticket = 0;
            agent.nav_start = NavStartCache::invalid();
            agent.pending_goal = None;
            agent.pending_order = None;
            agent.order = OrderIntent::inactive();
            agent.heading = Vec3::ZERO;
        }
        if let Some(mut a) = self.world.get_mut::<Agent>(entity) {
            a.hp = 0.0;
        }
        if let Some(mut v) = self.world.get_mut::<Velocity>(entity) {
            v.0 = CVEC_ZERO;
        }
        let _ = self.brains.set_tier(victim, Tier::Offline);
        if let Some(brain) = self.brains.brain_mut(victim) {
            brain.goal = None;
            brain.plan.clear();
            brain.step = 0;
            brain.dirty = false;
        }
        if self.lua.is_some() {
            self.facts.push(super::WorldFact {
                slot: victim as u32,
                generation: self.agents[victim].generation,
                kind: super::FactKind::Death {
                    killer: self.agents.get(killer).map(|a| (killer as u32, a.generation)),
                },
            });
        }
        counters.kills += 1;
        counters.deaths += 1;
    }

    fn prepare_timed_step(
        agents: &[AgentSim],
        brain: &AgentBrain,
        combat: &CombatCtx,
        now: u64,
        tick: u64,
        i: usize,
    ) -> Option<TimedStep> {
        if combat.scan_alive[i] == 0 {
            return None;
        }
        let c = &agents[i].combat;
        if c.extra.downed {
            return None;
        }
        let action = brain
            .current_action()
            .filter(|&a| !brain.dirty && brain.has_plan() && is_timed_action(a))
            .filter(|&a| a == npc::ACT_HEAL || !(c.panic && now < c.panic_until_tick))
            .unwrap_or(NO_ACTION);
        let entering = c.timed_action != action;
        let mut step = TimedStep {
            slot: i,
            action,
            target: None,
            ready_tick: 0,
            fire_ready: false,
        };
        match action {
            NO_ACTION if !entering => return None,
            npc::ACT_FIRE | npc::ACT_CLOSE_DISTANCE => {
                let Some(t) = c.target.map(|t| t as usize).filter(|&t| {
                    t < agents.len() && agents[t].combat.alive && Self::agents_target_hostile(agents, i, t, tick)
                }) else {
                    return Some(step);
                };
                let distance = Self::scan_distance(&combat.pos, i, t);
                let weapon = combat.weapons[i];
                let range = Self::extra_finish_range(combat, &agents[t].combat, weapon.range);
                step.target = Some((t, distance));
                // No state change for an ongoing action that is still waiting.
                // New actions must always run their entry code, even on cooldown.
                if action == npc::ACT_FIRE {
                    let cooldown = if c.last_shot_tick == 0 { 0 } else {
                        c.last_shot_tick.saturating_add(weapon.interval_ticks)
                    };
                    let aim = c.aim_since.saturating_add(
                        weapon.interval_ticks.min(combat.timing.aim_ticks)
                    );
                    step.ready_tick = cooldown.max(aim);
                    if !entering
                        && distance <= range
                        && c.ammo != 0
                        && tick < step.ready_tick
                    {
                        return None;
                    }
                } else if !entering
                    && distance > range
                    && tick < Self::close_approach_deadline(combat, c, &agents[t].combat, i)
                {
                    return None;
                }
            }
            npc::ACT_RELOAD
                if !entering
                    && tick.saturating_sub(c.action_start_tick) < combat.timing.reload_ticks =>
            {
                return None;
            }
            _ => {}
        }
        Some(step)
    }

    fn sync_fire_facts(
        brain: &mut AgentBrain,
        domain: &gwe_goap::Domain,
        ammo: u32,
        target_hp: f32,
    ) -> bool {
        brain.ws.set_num(npc::N_AMMO, ammo as f32);
        brain.ws.set_num(npc::N_ENEMY_HP, target_hp);
        brain.current_step_applicable(domain)
    }

    /// Per-agent `ACT_FIRE` pass before the fire queue (plan 58, C1/C2):
    /// cheap target/range/ammo transitions that need no ray, and enqueueing of
    /// a ready shot with its weapon-ready tick (age priority in the queue).
    fn combat_prepare_fire(
        &mut self,
        step: TimedStep,
        tick: u64,
        counters: &mut TickCounters,
        fire_reqs: &mut Vec<(u64, u32)>,
    ) {
        let i = step.slot;
        let Some((t, dist)) = step.target else {
            self.combat_drop_target(i, true);
            self.combat.replan_other += 1;
            return;
        };
        let wpn = self.combat.weapons[i];
        if dist > Self::extra_finish_range(&self.combat, &self.agents[t].combat, wpn.range) {
            // The enemy slipped out of range: replan (close_distance).
            let t_hp = self.combat_hp(t);
            let ammo = self.agents[i].combat.ammo as f32;
            if let Some(brain) = self.brains.brain_mut(i) {
                brain.ws.set_fact(npc::F_ALERT);
                brain.ws.set_fact(npc::F_OUT_OF_RANGE);
                brain.ws.set_num(npc::N_ENEMY_HP, t_hp);
                brain.ws.set_num(npc::N_AMMO, ammo);
                brain.mark_dirty();
            }
            self.combat.replan_other += 1;
            return;
        }
        if self.agents[i].combat.ammo == 0 {
            // Out of ammo: the fire precondition genuinely fails on the
            // pre-action state (no shot is performed) and the brain replans
            // to reload (plan 58, C1).
            if let Some(brain) = self.brains.brain_mut(i) {
                brain.ws.set_num(npc::N_AMMO, 0.0);
            }
            self.combat.replan_precondition += 1;
            self.step_brain(i, counters);
            return;
        }
        let combat = &self.agents[i].combat;
        if combat.maneuver.is_some() {
            return;
        }
        let ready_tick = step.ready_tick;
        if tick < ready_tick {
            return;
        }
        // Plan 58 C1: pre-action applicability is checked on the synced state
        // before the action; a genuinely inapplicable ready step replans
        // right away instead of entering the fire queue.
        let t_hp = self.combat_hp(t);
        let ammo = self.agents[i].combat.ammo;
        let applicable = self.brains.brain_mut(i).is_some_and(|brain| {
            Self::sync_fire_facts(brain, &self.domain, ammo, t_hp)
        });
        if !applicable {
            self.combat.replan_precondition += 1;
            self.step_brain(i, counters);
            return;
        }
        fire_reqs.push((ready_tick, i as u32));
    }

    // A volley sees one immutable world geometry and one position snapshot.
    // Only batch a prefix that fits *both* budgets even if every ray is
    // consumed. A later casualty can invalidate a result, never grant it.
    fn volley_los(
        &self,
        requests: &[(u64, u32)],
        rays: &mut [Option<VolleyRay>],
        hearing: &mut [Vec<u64>],
    ) {
        let _zone = gwe_profiler::zone!("combat/volley_los");
        let agents = &self.agents;
        let pos = &self.combat.pos;
        let physics = &self.physics;
        let blocks = &self.combat.listener_blocks;
        debug_assert_eq!(rays.len(), requests.len());
        debug_assert!(hearing.len() <= requests.len());
        // Hearing scans cover the entire crowd. Make each one stealable
        // immediately, alongside bounded ray batches. The ordered commit
        // below only needs a single barrier for both kinds of result.
        let grain = rays.len().div_ceil(rayon::current_num_threads() * 3).clamp(4, 16);
        let cast = |out: &mut [Option<VolleyRay>], shots: &[(u64, u32)]| {
            let _z = gwe_profiler::tracy_zone!(rayon, "worker/combat/volley_los");
            for (slot, &(_, shooter)) in out.iter_mut().zip(shots) {
                let i = shooter as usize;
                *slot = agents[i].combat.target.and_then(|target| {
                    let j = target as usize;
                    (agents.get(j)?.combat.alive && Self::agents_hostile(agents, i, j))
                        .then(|| VolleyRay {
                            target: j,
                            hit: combat_ray(physics, pos[i], pos[j]),
                            dir: volley_direction(pos[i], pos[j]),
                        })
                });
            }
        };
        rayon::in_place_scope(|scope| {
            for (out, &(_, shooter)) in hearing.iter_mut().zip(requests) {
                scope.spawn(move |_| {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/combat/hearing_range");
                    hearing_range(blocks, &pos[..agents.len()], pos[shooter as usize], out);
                });
            }
            let mut chunks = rays.chunks_mut(grain).zip(requests.chunks(grain));
            let first = chunks.next();
            for (out, shots) in chunks {
                scope.spawn(move |_| cast(out, shots));
            }
            if let Some((out, shots)) = first {
                cast(out, shots);
            }
        });
    }

    // The projected danger cone behind a mutant is finite even for a rifle.
    // Keep the immediate segment's capsule test separate from this cone.
    fn mutant_backstop(length: f32, along: f32, lateral_sq: f32, dy: f32, range: f32) -> bool {
        if length < 0.1 || along < length || dy.abs() >= 2.5 {
            return false;
        }
        let radius = (along * (0.95 / length.max(3.) + 0.015)).min(3.5);
        lateral_sq <= radius * radius
            && along * along + lateral_sq <= range.min(length + 20.).powi(2)
            && (along - length).powi(2) + lateral_sq <= 21. * 21.
    }

    // Query the same frozen positions used by the authoritative LOS ray.
    // NPCs hold fire without changing the damage rules for stray projectiles.
    fn blocked_lane_side(&mut self, shooter: usize, target: usize) -> Option<i8> {
        let mutant = self.agent_is_dog(target);
        let agents = &self.agents;
        if (agents[shooter].squad.is_none() && !mutant)
            || !self.combat.zone_policy.is_some_and(|p| {
                p.guard_allies && p.mode == gwe_configs::zone_tactics::Mode::Combat
            })
        {
            return None;
        }
        let positions = &self.combat.pos;
        let from = positions[shooter];
        let to = positions[target];
        let line = to - from;
        let length_sq = line.length_squared();
        if length_sq < 1e-6 {
            return Some(0);
        }
        let length = length_sq.sqrt();
        let limit = if mutant {
            (self.combat.weapons[shooter].range.min(length + 20.) / length).max(1.0)
        } else {
            1.0
        };
        let end = from + line * limit;
        let margin = if mutant { Vec3::splat(3.5) } else { Vec3::new(0.45, 1.2, 0.45) };
        let candidate = |i: usize| {
            let ally = &agents[i];
            if i == shooter || i == target || ally.removed || !ally.combat.alive
                || Self::agents_hostile(agents, shooter, i)
            {
                return None;
            }
            let offset = positions[i] - from;
            let t = offset.dot(line) / length_sq;
            if t <= 0.0 || t > limit || (!mutant && t >= 1.) {
                return None;
            }
            let d = offset - t * line;
            if t >= 1. {
                if self.life.dog_matches(i, ally.generation) || !Self::mutant_backstop(
                    length, t * length, d.length_squared(), positions[i].y - to.y,
                    self.combat.weapons[shooter].range,
                ) {
                    return None;
                }
            } else if d.x * d.x + d.z * d.z > 0.45 * 0.45 || !(-1.2..=0.6).contains(&d.y) {
                return None;
            }
            let cross = line.x * d.z - line.z * d.x;
            let side = if cross > 0.0 { -1 } else if cross < 0.0 { 1 } else { 0 };
            Some((t, side))
        };
        // A blocker from the previous attempt is only a witness. If it has
        // moved, died or changed teams, scan the full current lane.
        if let Some((t, side)) = agents[shooter].combat.lane_blocker
            .filter(|&i| self.combat.scan_alive.get(i).is_some_and(|&alive| alive != 0))
            .and_then(candidate)
        {
            if t < 1.0 {
                return Some(side);
            }
        }
        let mut direct = None;
        let mut behind = None;
        self.combat.search.visit_box_until(
            positions, &self.combat.scan_alive, from.min(end) - margin, from.max(end) + margin, |i| {
                let Some((t, side)) = candidate(i) else { return false };
                if t < 1.0 {
                    direct = Some((i, side));
                    return true;
                }
                if behind.is_none_or(|(nearest, _, _)| t < nearest) {
                    behind = Some((t, side, positions[i]));
                }
                false
            },
        );
        self.agents[shooter].combat.lane_blocker = direct.map(|(i, _)| i);
        if let Some((_, side)) = direct {
            return Some(side);
        }
        if let Some((_, side, ally)) = behind {
            // A solid surface behind the target can shield the ally.
            if !combat_ray(&self.physics, from, ally).1 {
                self.combat.mutant_support_metrics.held_fire_behind += 1;
                return Some(side);
            }
        }
        None
    }

    /// Attempts one queued ready shot (fire-confirmation queue, plan 58 C1/C2).
    ///
    /// Returns `true` when an authoritative LOS ray was consumed. Damage is
    /// only applied after the *current* raycast of this shot; a positive
    /// earlier contact never replaces it.
    fn combat_fire_attempt(
        &mut self,
        prepared: Option<VolleyRay>,
        ranges: &[u64],
        i: usize,
        ready_tick: u64,
        tick: u64,
        counters: &mut TickCounters,
    ) -> bool {
        if self.agents[i].combat.extra.downed || self.combat_expire_mutant_contact(i, tick) {
            return false;
        }
        let n = self.agents.len();
        let t = match self.agents[i].combat.target {
            Some(t32) => {
                let t = t32 as usize;
                if t < n
                    && self.agents[t].combat.alive
                    && Self::agents_target_hostile(&self.agents, i, t, tick)
                {
                    t
                } else {
                    // Target died / became invalid after queueing (e.g. another
                    // shooter in this tick): drop the contact without a shot.
                    self.combat_drop_target(i, true);
                    self.combat.replan_other += 1;
                    return false;
                }
            }
            None => {
                self.combat_drop_target(i, true);
                self.combat.replan_other += 1;
                return false;
            }
        };
        let wpn = self.combat.weapons[i];
        let dist = self.combat_pos_dist(i, t);
        if dist > Self::extra_finish_range(&self.combat, &self.agents[t].combat, wpn.range) {
            let t_hp = self.combat_hp(t);
            let ammo = self.agents[i].combat.ammo as f32;
            if let Some(brain) = self.brains.brain_mut(i) {
                brain.ws.set_fact(npc::F_ALERT);
                brain.ws.set_fact(npc::F_OUT_OF_RANGE);
                brain.ws.set_num(npc::N_ENEMY_HP, t_hp);
                brain.ws.set_num(npc::N_AMMO, ammo);
                brain.mark_dirty();
            }
            self.combat.replan_other += 1;
            return false;
        }
        if self.agents[i].combat.ammo == 0 {
            if let Some(brain) = self.brains.brain_mut(i) {
                brain.ws.set_num(npc::N_AMMO, 0.0);
            }
            self.combat.replan_precondition += 1;
            self.step_brain(i, counters);
            return false;
        }
        // Plan 58 C1: check applicability on the state *before* the shot
        // (ammo / enemy hp synced from reality, facts as planned).
        let t_hp = self.combat_hp(t);
        let ammo = self.agents[i].combat.ammo;
        let applicable = self.brains.brain_mut(i).is_some_and(|brain| {
            Self::sync_fire_facts(brain, &self.domain, ammo, t_hp)
        });
        if !applicable {
            // Genuine precondition failure (e.g. the target died by another
            // shooter): the action is not performed and the brain replans.
            self.combat.replan_precondition += 1;
            self.step_brain(i, counters);
            return false;
        }
        // Authoritative ray of this shot (its own quota / reserve).
        // A panic / squad alert can invalidate a queued plan. Recheck
        // everything above, and never apply a ray to a different target.
        let ray = match prepared {
            Some(ray) if ray.target == t => ray.hit,
            _ => combat_ray(&self.physics, self.combat.pos[i], self.combat.pos[t]),
        };
        if !record_los(ray, counters) {
            // Lost line of sight: give up this target.
            self.combat_drop_target(i, true);
            self.combat.replan_other += 1;
            return true;
        }
        self.remember_squad_threat(i, t, self.combat.pos[t], memory::ThreatSource::Sight, tick);
        if let Some(side) = self.blocked_lane_side(i, t) {
            #[cfg(test)]
            if let Some(metrics) = &mut self.combat.tactics_metrics {
                metrics.held_fire += 1;
                let start = metrics.blocked_since.entry(i).or_insert((t, tick));
                if start.0 != t {
                    metrics.switched += 1;
                    *start = (t, tick);
                }
            }
            self.try_lane_step(i, t, tick, side, counters);
            // The LOS ray consumed quota, but the queued action can retry.
            return true;
        }
        // Do not spend ammunition or advance RNG without a valid shot ID.
        if self.shots.bullet_ids_exhausted() || !self.combat_flight_available() {
            return false;
        }
        if !self.extra_claim_finish(i, t, tick) {
            self.combat_drop_target(i, true);
            return true;
        }
        self.agents[i].combat.last_shot_tick = tick;
        let ammo = self.agents[i].combat.ammo.saturating_sub(1);
        self.agents[i].combat.ammo = ammo;
        #[cfg(test)]
        if let Some(record) = self.combat.tactics_metrics.as_mut().and_then(|m| m.first_contact.get_mut(i)) {
            record.1.get_or_insert((tick, t));
        }
        #[cfg(test)]
        if let Some(record) = self.combat.tactics_metrics.as_mut().and_then(|m| m.last_shot.get_mut(i)) {
            *record = Some((tick, t));
        }
        #[cfg(test)]
        if let Some(metrics) = &mut self.combat.tactics_metrics {
            if let Some((target, start)) = metrics.blocked_since.remove(&i) {
                if target == t {
                    metrics.resumed_ticks.push(tick.saturating_sub(start));
                } else {
                    metrics.switched += 1;
                }
            }
        }
        counters.shots += 1;
        // Plan 73 E0 / plan 98 E1: surface the shot on the shared event
        // stream (shooter eye position, direction to the target's eye) so
        // sound/FX consumers hear combat fire with a real position.
        // Sensors gather ECS positions before this volley. Movement starts
        // after fire, so a matching LOS request shares the same endpoints.
        let (from, dir, to) = match prepared {
            Some(ray) if ray.target == t => {
                let from = self.combat.pos[i];
                (from, ray.dir, self.combat.pos[t])
            }
            _ => {
                let from = self.combat_ecs_pos(i);
                let to = self.combat_ecs_pos(t);
                (from, volley_direction(from, to), to)
            }
        };
        let origin = [from.x, from.y + COMBAT_EYE_HEIGHT, from.z];
        self.combat_noise(i, ranges);
        let rng_before = self.agents[i].rng;
        let roll = {
            let mut rng = self.agents[i].rng;
            let r = next_f32(&mut rng);
            self.agents[i].rng = rng;
            r
        };
        let hit = roll < wpn.hit_chance;
        // Plan 98 E1: one confirmed combat shot yields the same fact pair as
        // the bullet paths — `ShotFired` with its deterministic FX seed and
        // remaining magazine, followed by `BulletImpact`. The seed derives
        // from the pre-draw RNG state and the tick, so the gameplay draw
        // sequence is unchanged.
        let seed =
            ((rng_before ^ (rng_before >> 32)) as u32) ^ (tick as u32).wrapping_mul(0x9E37_79B9);
        if self.defer_combat_shot(tick, i as u32, origin, dir, seed, ammo, wpn.range, wpn.damage, hit) {
            self.combat_mark_covering_fire(i, tick);
        } else {
            self.combat_apply_position_fire(i, t, tick);
            let (kind, end, target) = if hit {
                (
                    BulletKind::ActorHit,
                    [to.x, to.y + COMBAT_EYE_HEIGHT, to.z],
                    Some(t as u32),
                )
            } else {
                (
                    BulletKind::Miss,
                    [
                        origin[0] + dir[0] * wpn.range,
                        origin[1] + dir[1] * wpn.range,
                        origin[2] + dir[2] * wpn.range,
                    ],
                    None,
                )
            };
            // The legacy shot confirms LOS up to the aimed position. Use
            // that prefix for nearby actors, regardless of the hit roll.
            self.combat_near_miss(
                i, Vec3::from_array(origin), to + Vec3::Y * COMBAT_EYE_HEIGHT, Some(t), tick, counters,
            );
            let hp_before = if hit { self.combat_hp(t) } else { 0.0 };
            let hp_after = if hit {
                let key = tick ^ (u64::from(seed) << 32) ^ u64::from(self.agents[i].id);
                self.combat_hp_after_damage(t, hp_before, wpn.damage, Some((key, false)))
            } else {
                0.0
            };
            // Record actual HP loss, including overkill, as for world hitscan.
            if self.shots.push_combat_shot(
                tick, i as u32, origin, dir, seed, ammo, kind, end, target, hp_before - hp_after,
            ) {
                self.shots.push_flight_segment(super::shots::FlightSegment {
                    bullet: self.shots.last_issued_bullet_id(),
                    tick,
                    from: origin,
                    to: (to + Vec3::Y * COMBAT_EYE_HEIGHT).to_array(),
                    source: Some(self.agents[i].character),
                    contact: hit.then_some(self.agents[t].character),
                    continues: false,
                });
            }
            if hit {
                counters.hits += 1;
                counters.damage_total += wpn.damage as f64;
                self.combat_set_hp(t, hp_after);
                self.combat.events.push((t as u64, wpn.damage as f64));
                // All simulation slots are NPCs. Player damage is owned by Actor.
                self.combat_emit_named(SimNamedEvent::Hit {
                    attacker: i as u32,
                    victim: t as u32,
                    damage: wpn.damage,
                });
                self.remember_squad_damage(t, i, from, tick);
                self.combat_on_damaged(i, t, hp_before, hp_after, tick, counters);
            }
        }
        // Plan 58 C1: the actual result (`hit / miss / target killed`) is
        // synced into the WS with priority over the nominal effect, then the
        // cursor is confirmed without re-validating the precondition on the
        // post-shot state.
        let target_hp = self.combat_hp(t);
        let ammo_f = self.agents[i].combat.ammo as f32;
        if let Some(brain) = self.brains.brain_mut(i) {
            brain.ws.set_fact(npc::F_IN_COMBAT);
            brain.ws.set_num(npc::N_ENEMY_HP, target_hp);
            brain.ws.set_num(npc::N_AMMO, ammo_f);
        }
        let goal_before = self.brains.brain(i).and_then(|b| b.goal);
        let outcome = self
            .brains
            .brain_mut(i)
            .map(|b| b.confirm_step(&self.domain));
        if let Some(outcome) = outcome {
            self.combat_confirm_outcome(i, npc::ACT_FIRE, goal_before, outcome, counters);
        }
        if !self.agents[t].combat.alive {
            self.combat_drop_target(i, true);
            self.combat.replan_other += 1;
        } else {
            let t_hp = self.combat_hp(t);
            let ammo_f = self.agents[i].combat.ammo as f32;
            if let Some(brain) = self.brains.brain_mut(i) {
                brain.ws.set_num(npc::N_ENEMY_HP, t_hp);
                brain.ws.set_num(npc::N_AMMO, ammo_f);
            }
        }
        // Plan 58 C2: time from weapon readiness to the actual attempt.
        let wait = tick.saturating_sub(ready_tick);
        #[cfg(test)]
        if let Some(metrics) = &mut self.combat.tactics_metrics {
            metrics.fire_wait.push(wait);
        }
        self.combat.fire_ready_wait_sum += wait;
        if wait > self.combat.fire_ready_wait_max {
            self.combat.fire_ready_wait_max = wait;
        }
        true
    }

    /// Bookkeeping of a confirmed timed action with the same counters / goal
    /// events as [`WorldSim::step_brain`] (plan 58, C1).
    fn combat_confirm_outcome(
        &mut self,
        index: usize,
        action: ActionId,
        goal_before: Option<GoalId>,
        outcome: StepOutcome,
        counters: &mut TickCounters,
    ) {
        match outcome {
            StepOutcome::Executed { .. } | StepOutcome::GoalReached => {
                let finished = matches!(outcome, StepOutcome::GoalReached);
                if action == npc::ACT_HEAL {
                    counters.heals += 1;
                    if !self.combat.enabled {
                        let entity = self.agents[index].entity;
                        if let Some(mut agent) = self.world.get_mut::<Agent>(entity) {
                            agent.hp = npc::HEAL_TO;
                        }
                    }
                } else if action == npc::ACT_FINISH_COMBAT && !self.combat.enabled {
                    counters.kills += 1;
                }
                if finished {
                    counters.reached += 1;
                    self.goal_events
                        .push((index as u64, Self::goal_label(goal_before)));
                    self.agents[index].goals_reached += 1;
                    self.agents[index].moving = false;
                    if let Some(brain) = self.brains.brain_mut(index) {
                        // Start a new cycle: clear the facts so a goal can be
                        // selected again.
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
            StepOutcome::Replan(reason) => {
                counters.replans += 1;
                self.agents[index].moving = false;
                match reason {
                    ReplanReason::PreconditionFailed => self.combat.replan_precondition += 1,
                    ReplanReason::GoalNotReached => self.combat.replan_goal_not_reached += 1,
                    ReplanReason::UnknownGoal | ReplanReason::UnknownAction => {
                        self.combat.replan_other += 1
                    }
                }
            }
            StepOutcome::NeedsPlan => {}
        }
    }

    /// `ACT_CLOSE_DISTANCE` step: completes in range, times out otherwise.
    fn combat_step_close(&mut self, step: TimedStep, tick: u64, counters: &mut TickCounters) {
        let i = step.slot;
        let Some((t, dist)) = step.target else {
            self.combat_drop_target(i, true);
            self.combat.replan_other += 1;
            return;
        };
        if !self.extra_claim_finish(i, t, tick) {
            self.combat_drop_target(i, true);
            return;
        }
        let wpn = self.combat.weapons[i];
        if dist <= Self::extra_finish_range(&self.combat, &self.agents[t].combat, wpn.range) {
            let t_hp = self.combat_hp(t);
            let ammo = self.agents[i].combat.ammo as f32;
            let hp = self.combat_hp(i);
            // Plan 58 C1: applicability is checked on the state before the
            // action (the planned target was out of range).
            let mut applicable = false;
            if let Some(brain) = self.brains.brain_mut(i) {
                brain.ws.set_fact(npc::F_ALERT);
                brain.ws.set_num(npc::N_ENEMY_HP, t_hp);
                brain.ws.set_num(npc::N_AMMO, ammo);
                brain.ws.set_num(npc::N_HP, hp);
                applicable = brain.current_step_applicable(&self.domain);
            }
            if !applicable {
                self.combat.replan_precondition += 1;
                self.step_brain(i, counters);
                return;
            }
            // Real result: the target is inside weapon range now.
            if let Some(brain) = self.brains.brain_mut(i) {
                brain.ws.clear_fact(npc::F_OUT_OF_RANGE);
            }
            let goal_before = self.brains.brain(i).and_then(|b| b.goal);
            let outcome = self
                .brains
                .brain_mut(i)
                .map(|b| b.confirm_step(&self.domain));
            if let Some(outcome) = outcome {
                self.combat_confirm_outcome(
                    i,
                    npc::ACT_CLOSE_DISTANCE,
                    goal_before,
                    outcome,
                    counters,
                );
            }
        } else if tick >= Self::close_approach_deadline(
            &self.combat, &self.agents[i].combat, &self.agents[t].combat, i,
        ) {
            // Cannot close the distance: give up this target.
            self.combat_drop_target(i, true);
            self.combat.replan_other += 1;
        }
    }

    /// `ACT_RELOAD` step: waits 2 s, then refills the magazine.
    fn combat_step_reload(&mut self, i: usize, tick: u64, counters: &mut TickCounters) {
        if tick.saturating_sub(self.agents[i].combat.action_start_tick)
            >= self.combat.timing.reload_ticks
        {
            // Plan 58 C1: the pre-action state still has the old magazine
            // (`ammo < 30`), which is what the reload precondition checks.
            let ammo = self.agents[i].combat.ammo as f32;
            if let Some(brain) = self.brains.brain_mut(i) {
                brain.ws.set_num(npc::N_AMMO, ammo);
            }
            let applicable = self
                .brains
                .brain(i)
                .map_or(false, |b| b.current_step_applicable(&self.domain));
            if !applicable {
                self.combat.replan_precondition += 1;
                self.step_brain(i, counters);
                return;
            }
            // Real result: the magazine is refilled, then the cursor confirms.
            self.agents[i].combat.ammo = COMBAT_MAGAZINE;
            if let Some(brain) = self.brains.brain_mut(i) {
                brain.ws.set_num(npc::N_AMMO, COMBAT_MAGAZINE as f32);
            }
            let goal_before = self.brains.brain(i).and_then(|b| b.goal);
            let outcome = self
                .brains
                .brain_mut(i)
                .map(|b| b.confirm_step(&self.domain));
            if let Some(outcome) = outcome {
                self.combat_confirm_outcome(i, npc::ACT_RELOAD, goal_before, outcome, counters);
            }
        }
    }

    /// Entering the timed `heal` step: drop the target, start retreating if hunted.
    fn combat_enter_heal(&mut self, i: usize, counters: &mut TickCounters) {
        self.clear_combat_target(i);
        self.agents[i].combat.los_candidate = None;
        if let Some(brain) = self.brains.brain_mut(i) {
            brain.ws.clear_fact(npc::F_ALERT);
            brain.ws.clear_fact(npc::F_IN_COMBAT);
            brain.ws.clear_fact(npc::F_OUT_OF_RANGE);
            brain.ws.set_num(npc::N_ENEMY_HP, 0.0);
            brain.ws.set_fact(npc::F_LOW_HP);
        }
        let n = self.agents.len();
        // Plan 72/S1: an ally that hit us (friendly fire) is not a threat to
        // flee from — only a hostile `last_attacker` starts the retreat.
        let flee = match self.agents[i].combat.last_attacker {
            Some(a) => {
                let a = a as usize;
                a < n
                    && self.agents[a].combat.alive
                    && self.combat_hostile(i, a)
                    && self.combat_pos_dist(i, a) <= COMBAT_FLEE_TRIGGER
            }
            None => false,
        };
        self.agents[i].combat.retreating = flee;
        if flee {
            counters.retreats += 1;
        }
    }

    /// `ACT_HEAL` step: retreat refresh + regeneration (after 1 s without damage).
    fn combat_step_heal(&mut self, i: usize, tick: u64, counters: &mut TickCounters) {
        let n = self.agents.len();
        if self.agents[i].combat.retreating {
            let keep = match self.agents[i].combat.last_attacker {
                Some(a) => {
                    let a = a as usize;
                    if a < n
                        && self.agents[a].combat.alive
                        && self.combat_hostile(i, a)
                    {
                        let d = self.combat_pos_dist(i, a);
                        // Keep running while the attacker still hunts this agent;
                        // stop once it lost the target and is out of the trigger radius.
                        d <= COMBAT_FLEE_SAFE
                            && (d <= COMBAT_FLEE_TRIGGER
                                || self.agents[a].combat.target == Some(i as u32))
                    } else {
                        false
                    }
                }
                None => false,
            };
            if !keep {
                self.agents[i].combat.retreating = false;
            }
        }
        if tick.saturating_sub(self.agents[i].combat.last_damaged_tick)
            >= self.combat.timing.heal_safe_ticks
        {
            if !self.extra_allow_heal(i) {
                return;
            }
            let hp = self.combat_hp(i);
            let max_hp = self
                .world
                .get::<Agent>(self.agents[i].entity)
                .map(|a| a.max_hp)
                .unwrap_or(100.0);
            let new_hp = (hp + COMBAT_HEAL_RATE * self.dt).min(max_hp);
            self.combat_set_hp(i, new_hp);
            if new_hp >= npc::HEAL_GOAL_HP {
                self.extra_finish_heal(i);
                // Plan 58 C1: the pre-action WS still holds the wounded state
                // (`F_LOW_HP`, `N_HP < 40`); the real healed hp and the cleared
                // trigger are confirmed afterwards on the actual result.
                let applicable = self
                    .brains
                    .brain(i)
                    .map_or(false, |b| b.current_step_applicable(&self.domain));
                if !applicable {
                    self.combat.replan_precondition += 1;
                    self.step_brain(i, counters);
                    return;
                }
                if let Some(brain) = self.brains.brain_mut(i) {
                    brain.ws.set_num(npc::N_HP, new_hp);
                    brain.ws.clear_fact(npc::F_LOW_HP);
                }
                let goal_before = self.brains.brain(i).and_then(|b| b.goal);
                let outcome = self
                    .brains
                    .brain_mut(i)
                    .map(|b| b.confirm_step(&self.domain));
                if let Some(outcome) = outcome {
                    self.combat_confirm_outcome(i, npc::ACT_HEAL, goal_before, outcome, counters);
                }
            }
        }
    }

    fn apply_timed_step(
        &mut self,
        step: TimedStep,
        tick: u64,
        counters: &mut TickCounters,
        fire_reqs: &mut Vec<(u64, u32)>,
    ) {
        let i = step.slot;
        let action = step.action;
        if action == NO_ACTION {
            self.agents[i].combat.timed_action = NO_ACTION;
            return;
        }
        if self.agents[i].combat.timed_action != action {
            self.agents[i].combat.timed_action = action;
            self.agents[i].combat.action_start_tick = tick;
            // Timed combat actions run in place: stop any leftover walk so the
            // commit-phase stuck detector does not interrupt an active plan.
            {
                let agent = &mut self.agents[i];
                agent.moving = false;
                agent.stuck_ticks = 0;
                agent.path.clear();
                agent.path_cursor = 0;
                agent.dest_node = None;
                agent.nav_pending = false;
                agent.heading = Vec3::ZERO;
            }
            if action == npc::ACT_HEAL {
                self.combat_enter_heal(i, counters);
            }
        }
        match action {
            npc::ACT_FIRE => self.combat_prepare_fire(step, tick, counters, fire_reqs),
            npc::ACT_CLOSE_DISTANCE => self.combat_step_close(step, tick, counters),
            npc::ACT_RELOAD => self.combat_step_reload(i, tick, counters),
            npc::ACT_HEAL => self.combat_step_heal(i, tick, counters),
            _ => {}
        }
    }

    /// Executor phase of the timed combat actions (`sim/combat_fire`).
    ///
    /// Plan 58, C2: ready shots go through the fire-confirmation queue (oldest
    /// weapon-ready tick first, bounded by the fire reserve plus every ray the
    /// target search left unused in this tick); the other timed actions keep
    /// their own passes. The search phase never spends the fire reserve.
    pub(crate) fn combat_fire(&mut self, tick: u64, counters: &mut TickCounters) {
        self.extra_issue_medkits(tick);
        self.extra_recover_wounded(tick, counters);
        let n = self.agents.len();
        let fire_zone = gwe_profiler::zone!("combat/prepare_fire");
        let mut fire_reqs = std::mem::take(&mut self.combat.fire_reqs);
        fire_reqs.clear();
        // Each chunk owns a reusable ordered list. Nothing written by a
        // previous action can affect another slot's plan, team or range.
        let now = self.tick;
        if crowd_parallel(n) && self.brains.len() >= n {
            let mut slots = std::mem::take(&mut self.combat.listener_slots);
            const { assert!(CROWD_CHUNK % 64 == 0) };
            slots.resize(n.div_ceil(64), 0);
            let mut hearing = std::mem::take(&mut self.combat.hearing_slots);
            hearing.resize(slots.len(), 0);
            let mut chunks = std::mem::take(&mut self.combat.timed_steps);
            chunks.resize_with(n.div_ceil(CROWD_CHUNK), Vec::new);
            let agents = &self.agents;
            let combat = &self.combat;
            let world = &self.world;
            let domain = &self.domain;
            let count = chunks.len();
            if self.dispatch_samples.len() < count {
                self.dispatch_samples.resize(count, Default::default());
            }
            let clock = dispatch::Dispatch::begin();
            let lanes = chunks
                .par_iter_mut()
                .zip(self.brains.brains_mut()[..n].par_chunks_mut(CROWD_CHUNK))
                .zip(slots.par_chunks_mut(CROWD_CHUNK / 64))
                .zip(hearing.par_chunks_mut(CROWD_CHUNK / 64))
                .zip(self.dispatch_samples[..count].par_iter_mut())
                .enumerate();
            dispatch::for_each_lane(
                lanes,
                |(chunk, ((((out, brains), mask), hear), sample))| {
                    let started = clock.now();
                    mask.fill(0);
                    hear.fill(0);
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/combat/prepare_fire");
                    let start = chunk * CROWD_CHUNK;
                    out.clear();
                    for (offset, brain) in brains.iter_mut().enumerate() {
                        let i = start + offset;
                        // Both the noise masks and timed actions use the
                        // frozen sensor snapshot. Skip dead slots before
                        // touching the much larger AgentSim records.
                        if combat.scan_alive[i] == 0 {
                            continue;
                        }
                        if agents[i].combat.target.is_none() {
                            let bit = 1 << (offset % 64);
                            // A panic cannot expire during this volley. It
                            // suppresses squad alerts but not hearing.
                            let c = &agents[i].combat;
                            if !(c.panic && now < c.panic_until_tick) {
                                mask[offset / 64] |= bit;
                            }
                            if agents[i].combat.los_candidate.is_none() {
                                hear[offset / 64] |= bit;
                            }
                        }
                        let Some(mut step) =
                            Self::prepare_timed_step(agents, brain, combat, now, tick, i)
                        else {
                            continue;
                        };
                        // Waiting heals have no HP write or retreat refresh.
                        // Their old HP is safe for the prepared shooter facts.
                        if step.action == npc::ACT_HEAL {
                            let c = &agents[i].combat;
                            if c.timed_action == npc::ACT_HEAL
                                && !c.retreating
                                && tick.saturating_sub(c.last_damaged_tick) < combat.timing.heal_safe_ticks
                            {
                                mask[offset / 64] &= !(1 << (offset % 64));
                                continue;
                            }
                        }
                        // Only the shooter owns these two facts. Leave action
                        // entry, failed checks and replanning to the owner.
                        if let Some(t) = step.ongoing_shot(agents, combat, tick) {
                            let hp = world.get::<Agent>(agents[t].entity).map_or(0., |a| a.hp);
                            let ammo = agents[i].combat.ammo;
                            step.fire_ready = Self::sync_fire_facts(brain, domain, ammo, hp);
                        }
                        out.push(step);
                    }
                    *sample = clock.end(started);
                },
            );
            self.fire_times = clock.finish(
                self.dispatch_samples[..count].iter().copied(),
                dispatch::batch_names!("mt/fire_prepare"),
            );
            self.combat.dense_hearing =
                hearing.iter().map(|w| w.count_ones() as usize).sum::<usize>() > n / 16;
            self.combat.listener_slots = slots;
            self.combat.hearing_slots = hearing;
            let _apply = gwe_profiler::zone!("combat/apply_prepared");
            self.combat.heal_steps.resize(n, false);
            self.combat.heal_steps.fill(false);
            for &step in chunks.iter().flatten() {
                // Healing is the only timed action that writes HP before
                // confirmation. Preserve the exact slot order even when a
                // heal finishes and clears timed_action in the same tick.
                if let (true, Some((t, _))) = (step.fire_ready, step.target) {
                    if !self.combat.heal_steps[t] {
                        fire_reqs.push((step.ready_tick, step.slot as u32));
                        continue;
                    }
                } else if step.action == npc::ACT_HEAL {
                    self.combat.heal_steps[step.slot] = true;
                }
                self.apply_timed_step(step, tick, counters, &mut fire_reqs);
                // Only an unfinished heal excludes the slot. Neither damage
                // nor a squad alert interrupts healing during confirmation.
                // Keep the independent hearing mask and the target-loss path.
                if step.action == npc::ACT_HEAL && self.combat_is_healing(step.slot) {
                    self.combat.listener_slots[step.slot / 64] &= !(1 << (step.slot % 64));
                }
            }
            // Choose the contiguous scan after action entry and healing.
            let slots = &mut self.combat.listener_slots;
            if slots.iter().map(|w| w.count_ones() as usize).sum::<usize>() > n / 16 {
                slots.clear();
            }
            self.combat.timed_steps = chunks;
        } else {
            for i in 0..n.min(self.brains.len()) {
                let brain = &self.brains.brains()[i];
                if let Some(step) =
                    Self::prepare_timed_step(&self.agents, brain, &self.combat, now, tick, i)
                {
                    self.apply_timed_step(step, tick, counters, &mut fire_reqs);
                }
            }
        }
        drop(fire_zone);
        let _confirm = gwe_profiler::zone!("combat/confirm_fire");
        // Fire-confirmation queue: age order (earliest ready shot first),
        // deterministic tie-break by agent index, bounded by the detailed
        // combat limit and by the remaining rays of this tick.
        let allowance = self.combat.los_budget;
        let detail_limit = self.combat.fire_detail_limit;
        // A stale target can consume a detailed check without using a
        // ray. Keep the whole detail prefix ordered even for few rays.
        if allowance != 0 {
            let _order = gwe_profiler::zone!("combat/fire_priority");
            // A simultaneous volley is already in slot order. Preserve
            // oldest-first priority when earlier shots were deferred.
            if !fire_reqs.is_sorted() {
                prioritize(&mut fire_reqs, detail_limit);
            }
        }
        let mut granted = 0usize;
        let mut detailed = 0usize;
        let prefix = fire_reqs.len().min(detail_limit);
        let mut rays = [None; COMBAT_FIRE_DETAIL_LIMIT];
        let mut ranges = std::mem::take(&mut self.combat.hearing_ranges);
        let mut prepared_noise = 0;
        let batch = prefix.min(allowance).min(rays.len());
        if batch >= 16 && crowd_parallel(n) {
            // Reserve geometry only for the first possible noise events.
            // Skipped shots consume no hearing quota. Later shots can still
            // use the ordinary scan if the prepared prefix was exhausted.
            if self.combat.dense_hearing && !self.combat.listener_blocks.is_empty() {
                prepared_noise = batch.min(self.combat.hear_budget as usize);
                if ranges.len() < prepared_noise {
                    ranges.resize_with(prepared_noise, Vec::new);
                }
            }
            self.volley_los(&fire_reqs[..batch], &mut rays[..batch], &mut ranges[..prepared_noise]);
        }
        let apply = gwe_profiler::zone!("combat/resolve_volley");
        for &(ready_tick, iu) in &fire_reqs[..prefix] {
            if granted >= allowance {
                break;
            }
            let i = iu as usize;
            let prepared = rays.get(detailed).copied().flatten();
            let near = ranges[..prepared_noise].get(detailed).map_or(&[][..], Vec::as_slice);
            detailed += 1;
            if self.combat_fire_attempt(prepared, near, i, ready_tick, tick, counters) {
                granted += 1;
                self.combat.los_granted_fire += 1;
            }
        }
        drop(apply);
        gwe_profiler::plot("combat/volley_requests", fire_reqs.len() as f64);
        gwe_profiler::plot("combat/volley_granted", granted as f64);
        // All remaining requests were deferred for the same reason.
        // The detail limit takes precedence when both limits are reached.
        let deferred = (fire_reqs.len() - detailed) as u64;
        self.combat.los_requests_fire += fire_reqs.len() as u64;
        self.combat.los_rejected_fire += deferred;
        if detailed == detail_limit {
            self.combat.fire_detail_deferred += deferred;
        }
        self.combat.los_budget = self.combat.los_budget.saturating_sub(granted);
        self.combat.listener_slots.clear();
        self.combat.hearing_slots.clear();
        self.combat.dense_hearing = false;
        self.combat.hearing_ranges = ranges;
        self.combat.fire_reqs = fire_reqs;
    }

    // ---- snapshot section (`Combat`, id 6) ----------------------------------

    /// Encodes the whole combat state into the `Combat` snapshot section.
    pub(crate) fn encode_combat_section(&self, level_archive: bool) -> Result<Vec<u8>, SnapshotError> {
        let n = self.agents.len();
        let mut w = Writer::with_capacity(64 + n * 48);
        // Preserve the v6 payload for worlds with purely ballistic damage.
        let physical = self.counters.non_ballistic_hits;
        let version = if self.agents.iter().any(|a| a.combat.extra.has_state()) {
            COMBAT_SECTION_VERSION
        } else if !level_archive && self.agents.iter().any(|a| {
            a.combat.maneuver.is_some_and(|m| m.pair.is_some())
                || a.combat.zone_retry.is_some_and(|(_, until)| self.tick < until)
        }) {
            9
        } else if self.agents.iter().any(|a| a.combat.mutant_contact_until != 0) {
            8
        } else if physical != 0 {
            7
        } else {
            6
        };
        w.u32(version);
        w.bool(self.combat.enabled);
        w.f32(self.combat.range_override);
        w.f32(self.combat.damage_override);
        w.f32(self.combat.heal_threshold);
        w.u32(n as u32);
        for a in &self.agents {
            let c = &a.combat;
            w.bool(c.alive);
            w.u8(c.team);
            w.bool(c.target.is_some());
            w.u32(c.target.unwrap_or(0));
            w.bool(c.los_candidate.is_some());
            w.u32(c.los_candidate.unwrap_or(0));
            w.u64(c.last_shot_tick);
            w.u32(c.ammo);
            w.u64(c.last_damaged_tick);
            w.bool(c.last_attacker.is_some());
            w.u32(c.last_attacker.unwrap_or(0));
            w.u64(c.action_start_tick);
            w.u32(c.timed_action);
            w.bool(c.retreating);
            // Wave 18C (section version 2): panic and cover timers.
            w.bool(c.panic);
            w.u64(c.panic_until_tick);
            w.u8(c.cover_side as u8);
            w.u64(if level_archive { 0 } else { c.cover_until_tick });
            // Plan 67 W2 (section version 3): scheduling age marks of the
            // bounded combat queues.
            w.u64(c.candidate_since_tick);
            w.u64(c.contact_checked_tick);
            tactics::encode(&mut w, c, version, level_archive);
            w.u64(c.aim_since);
            if version >= 8 { w.u64(c.mutant_contact_until); }
            if version >= 9 {
                let retry = c.zone_retry.filter(|&(_, until)| self.tick < until);
                w.bool(retry.is_some());
                if let Some((node, until)) = retry {
                    w.u32(node);
                    w.u64(until);
                }
            }
            if version >= 10 {
                c.extra.encode(&mut w, level_archive);
            }
        }
        w.u64(self.counters.shots);
        w.u64(self.counters.hits);
        w.f64(self.counters.damage_total);
        w.u64(self.counters.deaths);
        w.u64(self.counters.combat_los);
        w.u64(self.counters.combat_los_blocked);
        w.u64(self.counters.retreats);
        // Wave 18C reaction counters.
        w.u64(self.combat.squad_alerts);
        w.u64(self.combat.hear);
        w.u64(self.combat.panics);
        w.u64(self.combat.covers);
        // Plan 79/E5: the combat timing accumulators are profiler data of the
        // saved world and are reset after a load, so they are stored as zeros
        // (the payload layout is unchanged).
        w.u64(0); // sensors_ns_sum
        w.u64(0); // fire_ns_sum
        w.u64(0); // measured_ticks
        if version >= 7 { w.u64(physical); }
        Ok(w.finish())
    }

    /// Decodes and validates the `Combat` snapshot section (plan 67, W2/T2)
    /// without touching the live world. `tick` is the snapshot tick the
    /// restored scheduling marks are checked against. Returns `Ok(None)` when
    /// the snapshot has no section and the world runs without combat; a
    /// snapshot written with combat into a world without it (or the other way
    /// round) is a mismatch error.
    pub(crate) fn decode_combat_section(
        &self,
        data: Option<&[u8]>,
        tick: u64,
        is_mutant: impl Fn(usize) -> bool,
    ) -> Result<Option<CombatSnapshot>, String> {
        let Some(data) = data else {
            if self.combat.enabled {
                return Err(
                    "snapshot combat mismatch: snapshot has no Combat section, the world runs with --combat"
                        .to_owned(),
                );
            }
            return Ok(None);
        };
        let mut r = Reader::new(data);
        let err = |e: SnapshotError| format!("cannot restore combat state: {e}");
        let version = r.u32().map_err(err)?;
        if !(3..=COMBAT_SECTION_VERSION).contains(&version) {
            return Err(format!(
                "cannot restore combat state: unsupported Combat section version {version} (expected {COMBAT_SECTION_VERSION})"
            ));
        }
        let enabled = r.bool().map_err(err)?;
        if enabled != self.combat.enabled {
            return Err(format!(
                "snapshot combat mismatch: snapshot was saved with combat {}, the world runs with combat {}",
                onoff(enabled),
                onoff(self.combat.enabled)
            ));
        }
        let range = r.f32().map_err(err)?;
        let damage = r.f32().map_err(err)?;
        let threshold = r.f32().map_err(err)?;
        if range.to_bits() != self.combat.range_override.to_bits()
            || damage.to_bits() != self.combat.damage_override.to_bits()
            || threshold.to_bits() != self.combat.heal_threshold.to_bits()
        {
            return Err(format!(
                "snapshot combat config mismatch: range {}/{} damage {}/{} heal threshold {}/{}",
                range,
                self.combat.range_override,
                damage,
                self.combat.damage_override,
                threshold,
                self.combat.heal_threshold
            ));
        }
        let n = r.u32().map_err(err)? as usize;
        if n != self.agents.len() {
            return Err(format!(
                "snapshot combat mismatch: Combat section holds {n} agents, the world has {}",
                self.agents.len()
            ));
        }
        let mut states = Vec::with_capacity(n);
        let panic_ticks = self.combat.timing.panic_ticks;
        let cover_ticks = self.combat.timing.cover_ticks;
        for _ in 0..n {
            let alive = r.bool().map_err(err)?;
            // The value checks of the per-agent state (team parity, reference
            // ranges, timers, self/dead invariants) run once every state is
            // read, in [`validate_combat_states`] — the same rule set the
            // snapshot writer gate uses.
            let team = r.u8().map_err(err)?;
            let has_target = r.bool().map_err(err)?;
            let target_raw = r.u32().map_err(err)?;
            let target = if has_target { Some(target_raw) } else { None };
            let has_cand = r.bool().map_err(err)?;
            let cand_raw = r.u32().map_err(err)?;
            let los_candidate = if has_cand { Some(cand_raw) } else { None };
            let last_shot_tick = r.u64().map_err(err)?;
            let ammo = r.u32().map_err(err)?;
            let last_damaged_tick = r.u64().map_err(err)?;
            let has_att = r.bool().map_err(err)?;
            let att_raw = r.u32().map_err(err)?;
            let last_attacker = if has_att { Some(att_raw) } else { None };
            let action_start_tick = r.u64().map_err(err)?;
            let timed_action = r.u32().map_err(err)?;
            let retreating = r.bool().map_err(err)?;
            // Wave 18C fields (section version 2).
            let panic = r.bool().map_err(err)?;
            let panic_until_tick = r.u64().map_err(err)?;
            let side = r.u8().map_err(err)? as i8;
            let cover_until_tick = r.u64().map_err(err)?;
            // Plan 67 W2 (section version 3): scheduling age marks of the
            // bounded target-search and stale-contact queues.
            let candidate_since_tick = r.u64().map_err(err)?;
            let contact_checked_tick = r.u64().map_err(err)?;
            let (maneuver, suppressed_until, supporting_until, pressure_source) = if version >= 4 {
                tactics::decode(&mut r, n, tick, cover_ticks, self.nav.as_ref(), self.nav_y_offset, version)?
            } else {
                (None, 0, 0, None)
            };
            let aim_since = if version >= 6 { r.u64().map_err(err)? } else { 0 };
            if aim_since > tick {
                return Err("cannot restore combat state: aim starts in the future".into());
            }
            let mutant_contact_until = if version >= 8 { r.u64().map_err(err)? } else { 0 };
            let zone_retry = if version >= 9 && r.bool().map_err(err)? {
                let node = r.u32().map_err(err)?;
                let until = r.u64().map_err(err)?;
                if self.nav.as_ref().is_none_or(|graph| node as usize >= graph.node_count())
                    || until <= tick || until > tick.saturating_add(60 * u64::from(self.hz))
                {
                    return Err("cannot restore combat state: invalid zone retry".into());
                }
                Some((node, until))
            } else {
                None
            };
            let mut extra = if version >= 10 {
                extra::NpcState::decode(&mut r, n, tick, self.hz, alive, version)?
            } else {
                extra::NpcState::default()
            };
            if let Some(policy) = self.combat.zone_policy.filter(ZonePolicy::extra_active) {
                extra.retain_wound(policy);
            } else {
                extra.clear_wound();
            }
            states.push(AgentCombat {
                extra,
                mutant_contact_until,
                zone_retry,
                aim_since,
                alive,
                death_tick: u64::MAX,
                team,
                target,
                los_candidate,
                last_shot_tick,
                ammo,
                last_damaged_tick,
                last_attacker,
                action_start_tick,
                timed_action,
                retreating,
                panic,
                panic_until_tick,
                cover_side: side,
                lane_blocker: None,
                lane_step: None,
                cover_until_tick,
                cover_probe: None,
                candidate_since_tick,
                contact_checked_tick,
                maneuver,
                suppressed_until,
                pressure_source,
                supporting_until,
            });
        }
        // Plan 67 T3 + plan 72 S1 (owner decision 2026-12-27): the single
        // rule set of the `Combat` section — the same one the snapshot writer
        // gate ([`Self::validate_combat_save_state`]) runs on the live state.
        validate_combat_states(&states, tick, panic_ticks, cover_ticks, self.hz, is_mutant, |action| {
            is_timed_action(action) && self.domain.action(action).is_some()
        })?;
        let shots = r.u64().map_err(err)?;
        let hits = r.u64().map_err(err)?;
        let damage_total = r.f64().map_err(err)?;
        let deaths = r.u64().map_err(err)?;
        let combat_los = r.u64().map_err(err)?;
        let combat_los_blocked = r.u64().map_err(err)?;
        let retreats = r.u64().map_err(err)?;
        let squad_alerts = r.u64().map_err(err)?;
        let hear = r.u64().map_err(err)?;
        let panics = r.u64().map_err(err)?;
        let covers = r.u64().map_err(err)?;
        let sensors_ns_sum = r.u64().map_err(err)?;
        let fire_ns_sum = r.u64().map_err(err)?;
        let measured_ticks = r.u64().map_err(err)?;
        let non_ballistic_hits = if version >= 7 { r.u64().map_err(err)? } else { 0 };
        let contacts = hits.checked_add(non_ballistic_hits).ok_or("Combat hit count overflow")?;
        if !r.is_empty() {
            return Err(format!(
                "cannot restore combat state: Combat section has {} trailing bytes",
                r.remaining()
            ));
        }
        // Plan 67 T3 + plan 72 S1 (owner decision 2026-12-27): the counters
        // are finite, non-negative and consistent with the shots that fed
        // them. Every cross-agent reference (target, LOS candidate, attacker)
        // was range-checked against the same states in
        // [`validate_combat_states`].
        if !damage_total.is_finite() || damage_total < 0.0 {
            return Err(format!(
                "Combat section damage_total {damage_total} is invalid"
            ));
        }
        if hits > shots {
            return Err(format!(
                "Combat section hits {hits} exceed shots {shots}"
            ));
        }
        if deaths > contacts {
            return Err(format!(
                "Combat section deaths {deaths} exceed hits {contacts}"
            ));
        }
        if combat_los_blocked > combat_los {
            return Err(format!(
                "Combat section blocked LOS {combat_los_blocked} exceeds LOS checks {combat_los}"
            ));
        }
        if measured_ticks > tick {
            return Err(format!(
                "Combat section measured_ticks {measured_ticks} exceeds the snapshot tick {tick}"
            ));
        }
        if (contacts == 0 && damage_total != 0.0) || (contacts > 0 && damage_total <= 0.0) {
            return Err(format!(
                "Combat section damage_total {damage_total} does not match {contacts} hit(s)"
            ));
        }
        let mut alive_counts = [0u32; 2];
        for s in &states {
            if s.alive {
                alive_counts[(s.team & 1) as usize] += 1;
            }
        }
        Ok(Some(CombatSnapshot {
            states,
            alive_counts,
            shots,
            hits,
            non_ballistic_hits,
            damage_total,
            deaths,
            combat_los,
            combat_los_blocked,
            retreats,
            squad_alerts,
            hear,
            panics,
            covers,
            sensors_ns_sum,
            fire_ns_sum,
            measured_ticks,
        }))
    }

    /// Applies a validated `Combat` snapshot (plan 67, T2): an infallible
    /// swap in the commit phase, so no rollback path exists. The restored age
    /// marks keep the exact `(age, index)` priority of both bounded queues
    /// (plan 67, W2); the per-tick queue buffers are rebuilt from the agent
    /// states on the next tick.
    pub(crate) fn apply_combat_snapshot(&mut self, snap: CombatSnapshot) {
        for (i, s) in snap.states.into_iter().enumerate() {
            self.agents[i].combat = s;
        }
        self.combat.alive_counts = snap.alive_counts;
        self.combat.squad_threats.clear();
        self.combat.los_budget = COMBAT_LOS_BUDGET;
        self.combat.events.clear();
        self.combat.acquire_reqs.clear();
        self.combat.fire_reqs.clear();
        self.combat.stale_reqs.clear();
        self.combat.sensors_ns_sum = snap.sensors_ns_sum;
        self.combat.fire_ns_sum = snap.fire_ns_sum;
        self.combat.measured_ticks = snap.measured_ticks;
        self.combat.squad_alerts = snap.squad_alerts;
        self.combat.hear = snap.hear;
        self.combat.panics = snap.panics;
        self.combat.covers = snap.covers;
        self.counters.shots = snap.shots;
        self.counters.hits = snap.hits;
        self.counters.non_ballistic_hits = snap.non_ballistic_hits;
        self.counters.damage_total = snap.damage_total;
        self.counters.deaths = snap.deaths;
        self.counters.combat_los = snap.combat_los;
        self.counters.combat_los_blocked = snap.combat_los_blocked;
        self.counters.retreats = snap.retreats;
    }

    /// Plan 67 T3: cross-checks the decoded combat alive flags against the
    /// restored hit points of the `Sim` section (`alive` iff `hp > 0`, the
    /// explicit death state of a live world). Runs in the preparation phase,
    /// before the commit; a mismatch rejects the whole snapshot.
    pub(crate) fn validate_combat_against_hp(
        &self,
        snap: &CombatSnapshot,
        hp: &[f32],
    ) -> Result<(), String> {
        if snap.states.len() != hp.len() {
            return Err(format!(
                "Combat section holds {} agents, the Sim section {}",
                snap.states.len(),
                hp.len()
            ));
        }
        for (i, (state, &hp)) in snap.states.iter().zip(hp.iter()).enumerate() {
            combat_alive_matches_hp(i, state.alive, hp)?;
        }
        Ok(())
    }
    /// Plan 72 S1 + 70 B2: the write-side gate of the `Combat` section. The
    /// snapshot writer runs the very rules the reader enforces
    /// ([`validate_combat_states`], plus `alive` against the ECS hit points)
    /// on the live state, so a state the reader would reject is refused
    /// before the snapshot — and the previous save slot — is touched (plan 72
    /// S1: «До записи проверять семантику временного результата, сохранять
    /// предыдущий рабочий слот при ошибке»).
    ///
    /// Friendly fire can set `last_attacker`. A target with the same parity
    /// requires a confirmed contact with a dog.
    pub(crate) fn validate_combat_save_state(&self) -> Result<(), String> {
        let states: Vec<AgentCombat> = self.agents.iter().map(|a| a.combat.clone()).collect();
        validate_combat_states(
            &states,
            self.tick,
            self.combat.timing.panic_ticks,
            self.combat.timing.cover_ticks,
            self.hz,
            |slot| self.agent_is_dog(slot),
            |action| is_timed_action(action) && self.domain.action(action).is_some(),
        )?;
        for (i, s) in states.iter().enumerate() {
            combat_alive_matches_hp(i, s.alive, self.combat_hp(i))?;
        }
        Ok(())
    }
}

/// Plan 67 T3: `alive` iff `hp > 0` — the explicit death state of a live
/// world. One message pair for the reader
/// ([`WorldSim::validate_combat_against_hp`]) and the writer gate
/// ([`WorldSim::validate_combat_save_state`]).
fn combat_alive_matches_hp(i: usize, alive: bool, hp: f32) -> Result<(), String> {
    if alive && !(hp > 0.0) {
        return Err(format!("Combat section agent {i} is alive with hp {hp}"));
    }
    if !alive && hp != 0.0 {
        return Err(format!(
            "Combat section agent {i} is dead with hp {hp} (expected 0)"
        ));
    }
    Ok(())
}

/// Structural invariants of a list of combat states — the single rule set of
/// the reader ([`WorldSim::decode_combat_section`]) and of the writer gate
/// ([`WorldSim::validate_combat_save_state`]) (plans 67 T3, 72 S1, 70 B2).
///
/// * the team of slot `i` is its parity (`AgentCombat::new`), never
///   reassigned in a live world;
/// * every reference (`target`, `los_candidate`, `last_attacker`) exists and
///   points at another agent;
/// * `ammo` fits the magazine, the cover side is `-1..=1`, the timed action is
///   a domain action or `NO_ACTION`, and every timer / age mark is within the
///   snapshot `tick` (`panic_until_tick` within `tick + panic_ticks`,
///   `cover_until_tick` within `tick + cover_ticks`);
/// * a dead agent keeps no target, candidate or attacker and no
///   retreat/panic/cover/timed action;
/// * `target` and `los_candidate` normally refer to the opposing team. A
///   confirmed mutant contact permits targeting a dog of either parity.
///   `last_attacker` records friendly fire as well.
fn validate_combat_states(
    states: &[AgentCombat],
    tick: u64,
    panic_ticks: u64,
    cover_ticks: u64,
    hz: u32,
    is_mutant: impl Fn(usize) -> bool,
    is_known_action: impl Fn(u32) -> bool,
) -> Result<(), String> {
    let n = states.len();
    let panic_limit = tick.saturating_add(panic_ticks);
    let cover_limit = tick.saturating_add(cover_ticks);
    for (i, s) in states.iter().enumerate() {
        if s.team > 1 {
            return Err(format!(
                "Combat section agent {i} has invalid team {}",
                s.team
            ));
        }
        if s.team != (i & 1) as u8 {
            return Err(format!(
                "Combat section agent {i} has team {} (slot team is {})",
                s.team,
                i & 1
            ));
        }
        for (what, r) in [
            ("target", s.target),
            ("LOS candidate", s.los_candidate),
            ("attacker", s.last_attacker),
            ("pressure source", s.pressure_source),
            ("maneuver threat", s.maneuver.map(|m| m.threat)),
            ("maneuver support", s.maneuver.and_then(|m| m.support)),
        ] {
            if let Some(other) = r {
                if other as usize >= n {
                    return Err(format!(
                        "Combat section agent {i} {what} {other} is out of range ({n} agents)"
                    ));
                }
            }
        }
        if s.mutant_contact_until != 0
            && (!s.alive || s.mutant_contact_until > tick.saturating_add(60 * u64::from(hz))
                || !s.target.is_some_and(|target| is_mutant(target as usize)) || is_mutant(i))
        {
            return Err(format!("Combat section agent {i} has invalid mutant contact"));
        }
        if s.ammo > COMBAT_MAGAZINE {
            return Err(format!(
                "Combat section agent {i} has {} rounds (magazine {COMBAT_MAGAZINE})",
                s.ammo
            ));
        }
        if s.cover_side < -1 || s.cover_side > 1 {
            return Err(format!(
                "Combat section agent {i} has invalid cover side {}",
                s.cover_side
            ));
        }
        if s.candidate_since_tick > tick {
            return Err(format!(
                "Combat section agent {i} candidate_since_tick {} exceeds the snapshot tick {tick}",
                s.candidate_since_tick
            ));
        }
        if s.contact_checked_tick > tick {
            return Err(format!(
                "Combat section agent {i} contact_checked_tick {} exceeds the snapshot tick {tick}",
                s.contact_checked_tick
            ));
        }
        if s.last_shot_tick > tick {
            return Err(format!(
                "Combat section agent {i} last_shot_tick {} exceeds the snapshot tick {tick}",
                s.last_shot_tick
            ));
        }
        if s.last_damaged_tick > tick {
            return Err(format!(
                "Combat section agent {i} last_damaged_tick {} exceeds the snapshot tick {tick}",
                s.last_damaged_tick
            ));
        }
        if s.action_start_tick > tick {
            return Err(format!(
                "Combat section agent {i} action_start_tick {} exceeds the snapshot tick {tick}",
                s.action_start_tick
            ));
        }
        if s.panic_until_tick > panic_limit {
            return Err(format!(
                "Combat section agent {i} panic_until_tick {} exceeds tick {tick} + {panic_ticks}",
                s.panic_until_tick
            ));
        }
        if s.cover_until_tick > cover_limit {
            return Err(format!(
                "Combat section agent {i} cover_until_tick {} exceeds tick {tick} + {cover_ticks}",
                s.cover_until_tick
            ));
        }
        if s.timed_action != NO_ACTION && !is_known_action(s.timed_action) {
            return Err(format!(
                "Combat section agent {i} has invalid timed action {}",
                s.timed_action
            ));
        }
        let me = i as u32;
        if s.target == Some(me) || s.los_candidate == Some(me) || s.last_attacker == Some(me)
            || s.pressure_source == Some(me)
            || s.maneuver.is_some_and(|m| m.threat == me || m.support == Some(me))
        {
            return Err(format!("Combat section agent {i} refers to itself"));
        }
        if !s.alive {
            if s.target.is_some() || s.los_candidate.is_some() || s.last_attacker.is_some() {
                return Err(format!(
                    "Combat section dead agent {i} keeps a target, candidate or attacker"
                ));
            }
            if s.retreating || s.panic || s.cover_side != 0 || s.timed_action != NO_ACTION || s.maneuver.is_some() {
                return Err(format!(
                    "Combat section dead agent {i} keeps a retreat/panic/cover/timed action"
                ));
            }
        }
    }
    for (i, s) in states.iter().enumerate() {
        for (what, r) in [("target", s.target), ("LOS candidate", s.los_candidate)] {
            if let Some(other) = r {
                let other = other as usize;
                if states[other].team == s.team && !(what == "target" && s.mutant_contact_until != 0) {
                    return Err(format!(
                        "Combat section agent {i} {what} {other} is on its own team {}",
                        s.team
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Outcome of one authoritative network shot applied to an agent (wave 22C).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NetDamageOutcome {
    /// Health before the hit.
    pub hp_before: f32,
    /// Health after the hit (`0.0` when killed).
    pub hp_after: f32,
    /// `true` when the hit killed the agent.
    pub killed: bool,
}

impl WorldSim {
    /// Wave 22C: applies authoritative network damage `amount` to agent `target`.
    ///
    /// Returns `None` when `target` is out of range, already dead, or `amount` is not a finite
    /// positive number (the world is left untouched). A lethal hit uses the regular combat kill
    /// path (ECS `Agent::hp = 0`, movement cancelled, brain offline, death counters) without
    /// touching the RNG, so server-authoritative shots stay deterministic.
    pub fn apply_net_damage(&mut self, target: usize, amount: f32) -> Option<NetDamageOutcome> {
        self.apply_external_damage(target, amount, true)
    }

    /// Apply damage from a local physics event through the normal death path.
    pub fn apply_physics_damage(&mut self, target: usize, amount: f32) -> Option<NetDamageOutcome> {
        self.apply_external_damage(target, amount, false)
    }

    fn apply_external_damage(
        &mut self,
        target: usize,
        amount: f32,
        shot: bool,
    ) -> Option<NetDamageOutcome> {
        if target >= self.agents.len() || !amount.is_finite() || amount <= 0.0 {
            return None;
        }
        if !self.agent_alive(target) {
            return None;
        }
        let hp_before = self.combat_hp(target);
        // Reject lethal ingress before mutation. The subsequent simulation
        // still has a separate reservation for each agent and selector.
        if amount >= hp_before && self.lua.is_some() && self.facts.len() >= super::MAX_EXTERNAL_FACTS {
            return None;
        }
        let firearm = shot.then_some((self.counters.hits ^ self.tick.rotate_left(32), false));
        let hp_after = self.combat_hp_after_damage(target, hp_before, amount, firearm);
        self.combat_set_hp(target, hp_after);
        if shot {
            self.counters.shots += 1;
            self.counters.hits += 1;
        } else {
            self.counters.non_ballistic_hits += 1;
        }
        self.counters.damage_total += f64::from(amount);
        let tick = self.tick;
        self.agents[target].combat.last_damaged_tick = tick;
        self.agents[target].combat.last_attacker = None;
        let killed = hp_after <= 0.0;
        if killed {
            let mut tmp = TickCounters::default();
            self.combat_kill(target, usize::MAX, &mut tmp);
            self.counters.kills += tmp.kills;
            self.counters.deaths += tmp.deaths;
        }
        Some(NetDamageOutcome {
            hp_before,
            hp_after,
            killed,
        })
    }

    /// Wave 22C: `true` while agent `index` is alive in the combat state.
    pub fn net_agent_alive(&self, index: usize) -> bool {
        self.agent_alive(index)
    }

    /// Wave 22C: 3D distance (metres) between `from` and agent `target`, `None` for a bad index.
    pub fn net_agent_distance(&self, from: [f32; 3], target: usize) -> Option<f32> {
        if self.agent_removed(target) || !from.iter().all(|v| v.is_finite()) {
            return None;
        }
        let pos = self.combat_ecs_pos(target);
        let dx = pos.x - from[0];
        let dy = (pos.y + 0.6) - from[1];
        let dz = pos.z - from[2];
        Some((dx * dx + dy * dy + dz * dz).sqrt())
    }

    /// Wave 22C: line-of-sight check from `from` (shooter chest/eye) to agent `target`.
    ///
    /// Only static level geometry blocks ([`los_ray_blocked`]: every character
    /// capsule is transparent, `from` is normally outside the world), matching the
    /// combat LOS rules. Bad indices or non-finite origins return `false`.
    pub fn net_line_of_sight(&self, from: [f32; 3], target: usize) -> bool {
        if self.agent_removed(target) || !from.iter().all(|v| v.is_finite()) {
            return false;
        }
        let pos = self.combat_ecs_pos(target);
        self.net_observed_los(from, [pos.x, pos.y, pos.z])
    }

    /// Check a recorded NPC pose against statics without moving the live body.
    pub fn net_observed_los(&self, from: [f32; 3], feet: [f32; 3]) -> bool {
        if !from.iter().chain(&feet).all(|v| v.is_finite()) {
            return false;
        }
        let origin = Vec3::new(from[0], from[1], from[2]);
        let goal = Vec3::new(feet[0], feet[1] + 0.6, feet[2]);
        let dx = goal.x - origin.x;
        let dy = goal.y - origin.y;
        let dz = goal.z - origin.z;
        let dist = (dx * dx + dy * dy + dz * dz).sqrt();
        if dist <= 0.05 {
            return true;
        }
        let (_, blocked) = los_ray_blocked(&self.physics, origin, goal);
        !blocked
    }
}

#[derive(Default)]
struct AlternateLos {
    source: usize,
    excluded: u32,
    rays: [Option<(u32, (bool, bool))>; 3],
}

#[derive(Clone, Copy)]
struct VolleyRay {
    target: usize,
    hit: (bool, bool),
    dir: [f32; 3],
}

fn volley_direction(from: Vec3, to: Vec3) -> [f32; 3] {
    let origin = [from.x, from.y + COMBAT_EYE_HEIGHT, from.z];
    let dx = to.x - from.x;
    let dy = (to.y + COMBAT_EYE_HEIGHT) - origin[1];
    let dz = to.z - from.z;
    let len = (dx * dx + dy * dy + dz * dz).sqrt();
    if len > 1e-6 && len.is_finite() {
        [dx / len, dy / len, dz / len]
    } else {
        [0.0, 0.0, -1.0]
    }
}

fn combat_ray<P: PhysicsWorld + ?Sized>(physics: &P, a: Vec3, b: Vec3) -> (bool, bool) {
    let origin = Vec3::new(a.x, a.y + 0.6, a.z);
    let target = Vec3::new(b.x, b.y + 0.6, b.z);
    los_ray_blocked(physics, origin, target)
}

fn record_los((hit, blocked): (bool, bool), counters: &mut TickCounters) -> bool {
    counters.raycasts += 1;
    counters.combat_los += 1;
    if hit {
        counters.ray_hits += 1;
    }
    if blocked {
        counters.combat_los_blocked += 1;
    }
    !blocked
}

/// Eye-to-eye LOS raycast against the physics world: returns `(the ray hit
/// world geometry within the distance, the hit blocks the line)`.
///
/// The ray is cast with [`PhysicsWorld::cast_ray_world`], which excludes
/// every character capsule from the query: the shooter, the target and any
/// ally or enemy standing in between are transparent. A character in front
/// of a wall therefore never hides the wall behind it — the wall still
/// blocks the line. A hit closer than 5 cm to the target eye does not block
/// (the distance limit itself) and a zero-length ray is never blocked.
fn los_ray_blocked<P: PhysicsWorld + ?Sized>(physics: &P, eye: Vec3, goal: Vec3) -> (bool, bool) {
    let dx = goal.x - eye.x;
    let dy = goal.y - eye.y;
    let dz = goal.z - eye.z;
    let dist = (dx * dx + dy * dy + dz * dz).sqrt();
    if dist <= 1e-3 {
        return (false, false);
    }
    let hit = physics.cast_ray_world(eye, Vec3::new(dx, dy, dz), dist);
    (hit.hit, hit.hit && hit.distance < dist - 0.05)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listener_masks_match_scalar_distance_and_order_in_partial_blocks() {
        let origin = Vec3::new(0.5, 0., -1.);
        let points: Vec<_> = (0..131).map(|i| match i % 11 {
            0 => Vec3::new(60.5, 0., -1.),
            1 => Vec3::new(0.5, -40., -1.),
            2 => Vec3::new(f32::NAN, 1., 1.),
            _ => Vec3::new((i * 13 % 87) as f32, 2., (i * 7 % 61) as f32),
        }).collect();
        for n in 0..=points.len() {
            for alert in [true, false] {
                let r2 = if alert { 40. * 40. } else { 60. * 60. };
                let expected: Vec<_> = points[..n].iter().enumerate().filter_map(|(i, p)| {
                    let dist = (p.x - origin.x).powi(2) + (p.y - origin.y).powi(2)
                        + (p.z - origin.z).powi(2);
                    (dist <= r2 || (alert && dist.is_nan())).then_some(i)
                }).collect();
                let blocks: Vec<_> = points[..n].chunks_exact(8).map(ListenerBlock::pack).collect();
                let mut scan = ListenerScan::default();
                let got: Vec<_> = std::iter::from_fn(|| if alert {
                    scan.next::<true>(&points[..n], &blocks, &[], origin, r2)
                } else {
                    scan.next::<false>(&points[..n], &blocks, &[], origin, r2)
                }).collect();
                assert_eq!(got, expected);
            }
        }
    }

    #[test]
    fn hearing_subset_matches_dense_scan_without_hiding_squad_alerts() {
        let mut c = CombatCtx::new(&SimConfig::default(), 131, 60).unwrap();
        c.pos[7].x = 60.;
        c.pos[64].z = 61.;
        c.pos[130].y = f32::NAN;
        c.listener_blocks = c.pos.chunks_exact(8).map(ListenerBlock::pack).collect();
        c.hearing_slots = vec![1 << 7 | 1 << 63, 3, 5];
        for dense in [false, true] {
            c.dense_hearing = dense;
            let mut scan = ListenerScan::default();
            let heard: Vec<_> = std::iter::from_fn(|| {
                scan.next_candidate::<false>(&c, c.pos.len(), Vec3::ZERO, 3600.)
            }).collect();
            assert_eq!(heard, [7, 63, 65, 128]);
            let mut scan = ListenerScan::default();
            let alerts: Vec<_> = std::iter::from_fn(|| {
                scan.next_candidate::<true>(&c, c.pos.len(), Vec3::ZERO, 3600.)
            }).collect();
            assert_eq!(alerts, (0..131).filter(|&i| i != 64).collect::<Vec<_>>());
        }
    }

    #[test]
    fn prepared_hearing_matches_live_scan_across_partial_words_and_target_changes() {
        let n = 137;
        let mut c = CombatCtx::new(&SimConfig::default(), n, 60).unwrap();
        c.pos.fill(Vec3::ZERO);
        c.pos[7].z = COMBAT_HEAR_RADIUS;
        c.pos[63].x = COMBAT_HEAR_RADIUS + 0.1;
        c.pos[130].y = f32::NAN;
        c.pos[135].z = 200.;
        c.pos[136].x = COMBAT_HEAR_RADIUS;
        c.listener_blocks = c.pos.chunks_exact(8).map(ListenerBlock::pack).collect();
        c.dense_hearing = true;
        let mut ranges = vec![u64::MAX; 8];
        for origin in [Vec3::ZERO, Vec3::new(0.0, 0.0, 200.)] {
            hearing_range(&c.listener_blocks, &c.pos, origin, &mut ranges);
            assert_eq!(ranges.len(), 3);
            // The same distance masks must work after losses and acquisitions.
            for slots in [vec![0, 0, 0], vec![u64::MAX, 1, 0x1ff], vec![1 << 7, 0, 256]] {
                c.hearing_slots = slots;
                for team in 0..=1 {
                    let scan = |m: &[u64]| {
                        let mut iter = ListenerScan::opponents(team);
                        std::iter::from_fn(|| iter.next_audible(&c, n, origin, m)).collect::<Vec<_>>()
                    };
                    assert_eq!(scan(&ranges), scan(&[]));
                }
            }
        }
    }

    #[test]
    fn opponent_scans_match_slot_order_in_sparse_dense_and_partial_blocks() {
        let n = 131;
        let mut c = CombatCtx::new(&SimConfig::default(), n, 60).unwrap();
        c.pos.fill(Vec3::ZERO);
        c.pos[63].x = 61.0;
        c.listener_blocks = c.pos.chunks_exact(8).map(ListenerBlock::pack).collect();
        for team in [0, 1] {
            for dense in [true, false] {
                c.dense_hearing = dense;
                for slots in [vec![], vec![1 | 1 << 1 | 1 << 63, 0, 7]] {
                    c.hearing_slots = slots;
                    let mut scan = ListenerScan::opponents(team);
                    let actual: Vec<_> = std::iter::from_fn(|| {
                        scan.next_candidate::<false>(&c, n, Vec3::ZERO, 3600.)
                    }).collect();
                    let expected: Vec<_> = (0..n).filter(|&i| {
                        i != 63 && (i & 1) as u8 != team && (c.hearing_slots.is_empty()
                            || c.hearing_slots[i / 64] & (1 << (i % 64)) != 0)
                    }).collect();
                    assert_eq!(actual, expected);
                }
            }
        }
    }

    #[test]
    fn sparse_listener_iteration_skips_empty_words_and_preserves_edge_cases() {
        let mut c = CombatCtx::new(&SimConfig::default(), 195, 60).unwrap();
        c.listener_slots = vec![1 | (1 << 63), 0, 3, 5];
        c.pos[63].x = 60.0;
        c.pos[128].y = f32::NAN;
        c.pos[192].z = 61.0;
        let mut scan = ListenerScan::default();
        let heard: Vec<_> = std::iter::from_fn(|| {
            scan.next_candidate::<false>(&c, c.pos.len(), Vec3::ZERO, 3600.0)
        }).collect();
        assert_eq!(heard, [0, 63, 129, 194]);
        let mut scan = ListenerScan::default();
        let alerts: Vec<_> = std::iter::from_fn(|| {
            scan.next_candidate::<true>(&c, c.pos.len(), Vec3::ZERO, 3600.0)
        }).collect();
        assert_eq!(alerts, [0, 63, 128, 129, 194]);
    }

    #[test]
    fn distant_noise_keeps_a_listener_available_for_the_next_local_shot() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(4);
        begin_combat_tick(&mut sim, 3);
        sim.combat.pos.fill(Vec3::ZERO);
        sim.combat.pos[1].x = 30.;
        sim.combat.pos[3].x = 10.;
        sim.combat.weapons[0].range = 10.;
        for dense in [false, true] {
            sim.agents[0].combat.los_candidate = None;
            sim.agents[0].combat.candidate_since_tick = 0;
            sim.combat.hear_budget = 2;
            sim.combat.hearing_slots = vec![1];
            sim.combat.dense_hearing = dense;
            sim.combat_noise(1, &[]);
            assert_eq!(sim.combat.hearing_slots[0], 1);
            assert_eq!(sim.agents[0].combat.los_candidate, None);
            sim.combat_noise(3, &[]);
            assert_eq!(sim.combat.hearing_slots[0], 0);
            assert_eq!(sim.agents[0].combat.los_candidate, Some(3));
            assert_eq!(sim.agents[0].combat.candidate_since_tick, 3);
        }
    }

    #[test]
    fn listener_losing_a_target_hears_the_next_shot_in_the_same_volley() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(2);
        begin_combat_tick(&mut sim, 3);
        sim.combat.pos.fill(Vec3::ZERO);
        sim.combat.hear_budget = 2;
        sim.combat.listener_slots = vec![0];
        sim.combat.hearing_slots = vec![0];
        sim.agents[1].combat.target = Some(0);
        sim.combat_noise(0, &[]);
        assert!(sim.agents[1].combat.los_candidate.is_none());
        sim.combat_drop_target(1, true);
        assert_eq!(sim.combat.hearing_slots, [2]);
        sim.combat_noise(0, &[]);
        assert_eq!(sim.agents[1].combat.los_candidate, Some(0));
        assert_eq!(sim.agents[1].combat.candidate_since_tick, 3);
        assert_eq!(sim.combat.hearing_slots, [0]);
        assert_eq!(sim.combat.listener_slots, [2]);
    }

    #[test]
    fn staggered_sensing_preserves_rotated_order_for_short_and_partial_strides() {
        for n in 1..=3 * COMBAT_SENSE_STRIDE + 1 {
            for offset in 0..n {
                for slot in 0..COMBAT_SENSE_STRIDE {
                    let expected = (0..n)
                        .map(|k| (k + offset) % n)
                        .filter(|&i| i % COMBAT_SENSE_STRIDE == slot);
                    assert!(sense_order(n, offset, slot).eq(expected));
                }
            }
        }
    }

    #[test]
    fn local_los_prefixes_preserve_request_counts_drops_and_global_priority() {
        let n = 3 * LOS_CHUNK + 9;
        let check = |i: usize| match i % 11 {
            0 => CandidateCheck::Drop,
            1 => CandidateCheck::Empty,
            _ => CandidateCheck::Queue(((n - i) % 17) as u64),
        };
        let mut expected = Vec::new();
        let mut dropped = Vec::new();
        for i in 0..n {
            match check(i) {
                CandidateCheck::Queue(age) => expected.push((age, i as u32)),
                CandidateCheck::Drop => dropped.push(i as u32),
                CandidateCheck::Empty => {}
            }
        }
        expected.sort_unstable();
        let mut chunk = LosChunk::default();
        for quota in [0, 1, 31, 32, 33, COMBAT_LOS_BUDGET, n] {
            let mut queue = Vec::new();
            let mut drops = Vec::new();
            let mut requests = 0;
            for begin in (0..n).step_by(LOS_CHUNK) {
                let end = (begin + LOS_CHUNK).min(n);
                chunk.collect(begin..end, quota, check);
                let mut words = vec![0u64; (end - begin).div_ceil(64)];
                for i in begin..end {
                    if !matches!(check(i), CandidateCheck::Empty) {
                        words[(i - begin) / 64] |= 1 << (i % 64);
                    }
                }
                let mut sparse = LosChunk::default();
                sparse.collect(pending_ids(&words, begin), quota, check);
                assert_eq!(sparse.drop_slots, chunk.drop_slots);
                assert_eq!(sparse.pending, chunk.pending);
                assert_eq!(sparse.total, chunk.total);
                queue.extend_from_slice(&chunk.pending);
                drops.extend_from_slice(&chunk.drop_slots);
                requests += chunk.total;
            }
            prioritize(&mut queue, quota);
            queue.truncate(quota);
            assert_eq!(queue, expected[..quota.min(expected.len())]);
            assert_eq!(requests, expected.len());
            assert_eq!(drops, dropped);
        }
    }

    #[test]
    fn quota_preserves_age_and_slot_order_including_ties() {
        let input: Vec<_> = (0..8193).rev().map(|i| ((i % 7) as u64, i)).collect();
        let mut sorted = input.clone();
        sorted.sort_unstable();
        for limit in [0, 1, 256, 512, 8192, 8193, usize::MAX] {
            let mut queue = input.clone();
            prioritize(&mut queue, limit);
            let take = limit.min(queue.len());
            assert_eq!(queue[..take], sorted[..take]);
            queue[take..].sort_unstable();
            assert_eq!(queue, sorted);
        }
    }

    #[test]
    fn weapons_are_deterministic_and_in_range() {
        for i in 0..256usize {
            let a = weapon_for(i, 60, 0.0, 0.0);
            let b = weapon_for(i, 60, 0.0, 0.0);
            assert_eq!(a, b, "weapon of agent {i} must be deterministic");
            assert!(
                (WEAPON_RANGE_MIN..=WEAPON_RANGE_MAX).contains(&a.range),
                "agent {i} range {}",
                a.range
            );
            assert!((WEAPON_DAMAGE_MIN..=WEAPON_DAMAGE_MAX).contains(&a.damage));
            assert!((WEAPON_ACCURACY_MIN..=WEAPON_ACCURACY_MAX).contains(&a.hit_chance));
            let ticks = a.interval_ticks;
            assert!(
                ticks >= (WEAPON_INTERVAL_MIN_S * 60.0).round() as u64
                    && ticks <= (WEAPON_INTERVAL_MAX_S * 60.0).round() as u64,
                "agent {i} interval {ticks} ticks"
            );
        }
        // Overrides pin the constants.
        let pinned = weapon_for(7, 60, 25.0, 9.0);
        assert_eq!(pinned.range, 25.0);
        assert_eq!(pinned.damage, 9.0);
    }

    #[test]
    fn team_parity_and_default_agent_state() {
        let a = AgentCombat::new(4);
        let b = AgentCombat::new(5);
        assert_eq!(a.team, 0);
        assert_eq!(b.team, 1);
        assert!(a.alive);
        assert_eq!(a.ammo, COMBAT_MAGAZINE);
        assert_eq!(a.timed_action, NO_ACTION);
        assert!(a.target.is_none());
    }

    #[test]
    fn timed_action_set_matches_the_domain_actions() {
        assert!(is_timed_action(npc::ACT_FIRE));
        assert!(is_timed_action(npc::ACT_CLOSE_DISTANCE));
        assert!(is_timed_action(npc::ACT_RELOAD));
        assert!(is_timed_action(npc::ACT_HEAL));
        assert!(!is_timed_action(npc::ACT_ENGAGE));
        assert!(!is_timed_action(npc::ACT_FINISH_COMBAT));
        assert!(!is_timed_action(npc::ACT_GO_TO_POINT));
        assert!(!is_timed_action(npc::ACT_CHOOSE_POINT));
    }

    /// Physics world with an optional solid wall at `x = wall_x` (0.5 x 4 x 6
    /// m box standing on y = 0) and the given character capsules, stepped once
    /// so the queries see the freshly added colliders (Rapier BVH).
    fn los_test_world(wall_x: Option<f32>, characters: &[Vec3]) -> RapierPhysicsWorld {
        let mut world = RapierPhysicsWorld::new();
        if let Some(x) = wall_x {
            world
                .add_body(
                    &BodyDesc::static_body(ColliderShape::cuboid(0.25, 2.0, 3.0))
                        .at(Vec3::new(x, 1.0, 0.0)),
                )
                .expect("wall body");
        }
        for (i, &p) in characters.iter().enumerate() {
            let desc = CharacterControllerDesc::human(p).with_capsule(0.6, 0.35);
            world
                .create_character(&desc)
                .unwrap_or_else(|e| panic!("character {i}: {e}"));
        }
        world.step(1.0 / 60.0);
        world
    }

    #[test]
    fn los_through_an_ally_is_blocked_by_the_wall_behind_it() {
        // Shooter (x = 0) -> ally (x = 8) -> wall (x = 12) -> target (x = 20)
        // along +X, eyes at y = 1.0. The ally capsule is the nearest hit of a
        // plain ray; the wall behind it must still block the line.
        let world = los_test_world(
            Some(12.0),
            &[Vec3::new(8.0, 0.9, 0.0), Vec3::new(20.0, 0.9, 0.0)],
        );
        let eye = Vec3::new(0.0, 1.0, 0.0);
        let goal = Vec3::new(20.0, 1.0, 0.0);
        // The raw ray does hit the ally first (the old rule misread that as
        // "no obstacle" and let the line pass the wall).
        let raw = world.cast_ray(eye, Vec3::new(20.0, 0.0, 0.0), 20.0);
        assert!(
            raw.hit && raw.character.is_some() && raw.distance < 9.0,
            "the ally capsule must be the first hit of a full ray (hit {}, character {:?}, distance {})",
            raw.hit,
            raw.character,
            raw.distance
        );
        let (_hit, blocked) = los_ray_blocked(&world, eye, goal);
        assert!(
            blocked,
            "the wall behind the ally must block the line of sight"
        );
    }

    #[test]
    fn los_passes_through_characters_when_no_wall_stands_between() {
        // Shooter -> ally -> target, no wall: characters are transparent.
        let world = los_test_world(
            None,
            &[Vec3::new(8.0, 0.9, 0.0), Vec3::new(20.0, 0.9, 0.0)],
        );
        let eye = Vec3::new(0.0, 1.0, 0.0);
        let goal = Vec3::new(20.0, 1.0, 0.0);
        let (hit, blocked) = los_ray_blocked(&world, eye, goal);
        assert!(
            !hit && !blocked,
            "ally / target capsules must not block LOS (hit {hit}, blocked {blocked})"
        );
    }

    #[test]
    fn los_without_an_ally_is_blocked_by_the_wall() {
        let world = los_test_world(Some(12.0), &[Vec3::new(20.0, 0.9, 0.0)]);
        let eye = Vec3::new(0.0, 1.0, 0.0);
        let goal = Vec3::new(20.0, 1.0, 0.0);
        let (hit, blocked) = los_ray_blocked(&world, eye, goal);
        assert!(hit && blocked, "the wall alone must block the line");
    }

    // ---- plan 58 C1/C2: combat confirmation and LOS queues -----------------

    const TEST_ROOT: &str = r"D:\Games\GlobalWarRust";
    const TEST_Y: f32 = 10000.0;
    /// Shooter plan used by the manual executor tests.
    const TEST_FIRE_PLAN: [ActionId; 4] = [
        npc::ACT_FIRE,
        npc::ACT_FIRE,
        npc::ACT_FIRE,
        npc::ACT_FINISH_COMBAT,
    ];

    fn combat_assets_available() -> bool {
        let ok = std::path::Path::new(TEST_ROOT)
            .join("gamedata")
            .join("levels")
            .exists();
        if !ok {
            eprintln!("skipping: no game assets at {TEST_ROOT}");
        }
        ok
    }

    /// Real-level world for the combat executor tests (labx8, 60 Hz, real
    /// combat on, unlimited planning, no navigation, overlapping stress spawn
    /// so every requested agent index exists).
    /// Shared configuration of the real-level combat test worlds (labx8,
    /// 60 Hz, real combat on, unlimited planning, no navigation, overlapping
    /// stress spawn so every requested agent index exists).
    fn combat_test_config(agents: usize) -> SimConfig {
        SimConfig {
            root: TEST_ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents,
            hz: 60,
            plan_budget: 0,
            plan_budget_us: 0,
            nav_budget: 0,
            nav_budget_us: 0,
            no_nav: true,
            combat: true,
            allow_overlap_spawn: true,
            ..SimConfig::default()
        }
    }

    /// Real-level world for the combat executor tests.
    fn combat_test_world(agents: usize) -> WorldSim {
        let config = combat_test_config(agents);
        WorldSim::new(&config).expect("combat test world must build")
    }

    fn place_agent(sim: &mut WorldSim, i: usize, x: f32, y: f32, z: f32) {
        let entity = sim.agents[i].entity;
        if let Some(mut pos) = sim.world.get_mut::<Position>(entity) {
            pos.0 = crate::sim::cv(Vec3::new(x, y, z));
        }
    }

    /// Per-tick scan buffers and a full LOS budget without the sensor phase.
    fn begin_combat_tick(sim: &mut WorldSim, tick: u64) {
        sim.tick = tick;
        sim.combat.los_budget = COMBAT_LOS_BUDGET;
        sim.combat_prepare_scan();
    }

    fn tactical_test_world(agents: usize, wall: bool) -> WorldSim {
        let mut sim = combat_test_world(agents);
        let y = sim.nav_y_offset;
        let nodes = [
            gwe_nav::NodeDef { position: [0.0, 0.0, 0.0], links: [1, gwe_nav::INVALID_NODE, gwe_nav::INVALID_NODE, gwe_nav::INVALID_NODE] },
            gwe_nav::NodeDef { position: [0.0, 0.0, 1.0], links: [0, 2, gwe_nav::INVALID_NODE, gwe_nav::INVALID_NODE] },
            gwe_nav::NodeDef { position: [0.0, 0.0, 2.0], links: [1, gwe_nav::INVALID_NODE, gwe_nav::INVALID_NODE, gwe_nav::INVALID_NODE] },
        ];
        sim.nav = sim_snapshot::WorldNav::new(Some(NavGraph::from_nodes(
            1.0, 2.0, [-2.0, -1.0, -2.0], [8.0, 3.0, 4.0], &nodes,
        ).unwrap()));
        sim.physics = RapierPhysicsWorld::new();
        sim.physics.add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(16.0, 0.1, 16.0))
                .at(Vec3::new(0.0, y - CAPSULE_CENTER - 0.1, 0.0)),
        ).unwrap();
        if wall {
            sim.physics.add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(0.25, 2.0, 0.35))
                    .at(Vec3::new(4.0, y, 1.0)),
            ).unwrap();
        }
        sim.physics.step(sim.dt);
        place_agent(&mut sim, 0, 0.0, y, 0.0);
        place_agent(&mut sim, 1, 8.0, y, 0.0);
        if agents > 2 {
            place_agent(&mut sim, 2, 0.0, y, 0.0);
        }
        sim
    }

    fn memory_test_world(wall: bool) -> WorldSim {
        let mut sim = tactical_test_world(4, wall);
        let y = sim.nav_y_offset;
        sim.combat.zone_policy = Some(ZonePolicy {
            mode: gwe_configs::zone_tactics::Mode::Combat,
            coordinate: true,
            ..ZonePolicy::parse(include_str!("../../../plans/zone-tactics/zone_tactics.ltx"), 60).unwrap()
        });
        place_agent(&mut sim, 0, 0.0, y, 1.0);
        place_agent(&mut sim, 1, 8.0, y, 1.0);
        place_agent(&mut sim, 2, 0.0, y, 2.0);
        place_agent(&mut sim, 3, 0.0, y, 5.0);
        sim.agents[0].squad = Some(7);
        sim.agents[2].squad = Some(7);
        begin_combat_tick(&mut sim, 0);
        sim
    }

    #[test]
    fn zone_squad_memory_prioritizes_los_and_respects_blockers() {
        if !combat_assets_available() { return; }
        for wall in [false, true] {
            let mut sim = memory_test_world(wall);
            sim.remember_squad_damage(2, 1, sim.combat_ecs_pos(1), 0);
            let mut counters = TickCounters::default();
            sim.combat_on_damaged(1, 2, 100.0, 88.0, 0, &mut counters);
            assert_eq!(sim.agents[0].combat.target, None);
            assert_eq!(sim.agents[2].combat.target, None);
            assert_eq!(sim.remembered_squad_candidate(0, 0), Some(1));

            // Slot 3 is nearer, but the report gets the first ray on this round.
            sim.combat_sensors(0, &mut counters);
            assert_eq!(sim.agents[0].combat.target, Some(if wall { 3 } else { 1 }));
            assert_eq!(counters.combat_los_blocked > 0, wall);
        }
    }

    #[test]
    fn zone_squad_memory_expires_and_rejects_recycled_or_departed_contacts() {
        if !combat_assets_available() { return; }
        let mut sim = memory_test_world(false);
        let original = sim.combat_ecs_pos(1);
        sim.remember_squad_threat(2, 1, original, memory::ThreatSource::Sight, 0);
        sim.remember_squad_threat(2, 1, original + Vec3::X * 20.0, memory::ThreatSource::Hearing, 1);
        assert_eq!(sim.remembered_squad_candidate(0, 1), Some(1));

        place_agent(&mut sim, 1, original.x + 20.0, original.y, original.z);
        begin_combat_tick(&mut sim, 2);
        assert_eq!(sim.remembered_squad_candidate(0, 2), None);
        place_agent(&mut sim, 1, original.x, original.y, original.z);
        begin_combat_tick(&mut sim, 3);
        sim.agents[1].generation += 1;
        assert_eq!(sim.remembered_squad_candidate(0, 3), None);
        sim.remember_squad_damage(2, 1, original, 3);
        assert_eq!(sim.remembered_squad_candidate(0, 3), Some(1));

        let expires = 3 + (sim.zone_combat().unwrap().contact_ticks / 2).max(1);
        sim.prune_squad_threats(expires);
        assert!(sim.combat.squad_threats.is_empty());
        sim.remember_squad_damage(2, 1, original, expires);
        sim.agents[2].squad = Some(8);
        assert_eq!(sim.remembered_squad_candidate(0, expires), None);
        sim.prune_squad_threats(expires);
        assert!(sim.combat.squad_threats.is_empty());
    }

    #[test]
    fn heavy_hit_shock_escalates_once_on_wounding() {
        if !combat_assets_available() { return; }
        let mut sim = combat_test_world(2);
        let full = sim.combat.timing.panic_ticks;
        let shock = sim.combat.timing.shock_ticks;
        assert!(shock > 1 && shock < full);
        sim.combat_maybe_panic(0, 100., 99., 0);
        assert!(!sim.combat_is_panicking(0));
        sim.combat_maybe_panic(0, 99., 75., 0);
        assert_eq!(sim.agents[0].combat.panic_until_tick, shock);
        sim.tick = 1;
        sim.combat_maybe_panic(0, 75., 15., 1);
        assert_eq!(sim.agents[0].combat.panic_until_tick, 1 + full);
        sim.tick = 2;
        sim.combat_maybe_panic(0, 15., 10., 2);
        assert_eq!(sim.agents[0].combat.panic_until_tick, 1 + full);
        sim.tick = 1 + full;
        assert!(!sim.combat_is_panicking(0));
    }

    #[test]
    fn blocked_nearest_does_not_mask_exposed_hostile() {
        if !combat_assets_available() { return; }
        let mut sim = tactical_test_world(4, true);
        let y = sim.nav_y_offset;
        place_agent(&mut sim, 1, 8., y, 2.);
        place_agent(&mut sim, 3, 10., y, -2.);
        begin_combat_tick(&mut sim, 0);
        sim.combat_sensors(0, &mut TickCounters::default());
        assert_eq!(sim.agents[0].combat.target, Some(3));
    }

    #[test]
    fn volley_with_partial_hearing_prefix_matches_independent_queries() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = tactical_test_world(131, true);
        let y = sim.nav_y_offset;
        for i in 0..sim.agents.len() {
            place_agent(&mut sim, i, i as f32 * 0.6, y, (i % 3) as f32);
            sim.agents[i].combat.alive = true;
        }
        begin_combat_tick(&mut sim, 1);
        let pos = &sim.combat.pos[..sim.agents.len()];
        sim.combat.listener_blocks = pos.chunks_exact(8).map(ListenerBlock::pack).collect();
        let requests: Vec<_> = (0..34).step_by(2).map(|i| (1, i)).collect();
        for &(_, i) in &requests {
            sim.agents[i as usize].combat.target = Some(1);
        }
        sim.agents[2].combat.target = None;
        sim.agents[4].combat.target = Some(3);
        sim.agents[3].combat.alive = false;
        for width in [1, 8] {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(width).build().unwrap();
            let mut rays = vec![None; requests.len()];
            let mut ranges = vec![vec![u64::MAX]; 5];
            pool.install(|| sim.volley_los(&requests, &mut rays, &mut ranges));
            for (k, &(_, i)) in requests.iter().enumerate() {
                let origin = pos[i as usize];
                if i == 2 || i == 4 {
                    assert!(rays[k].is_none());
                } else {
                    let ray = rays[k].unwrap();
                    assert_eq!(ray.target, 1);
                    assert_eq!(ray.hit, combat_ray(&sim.physics, origin, pos[1]));
                    assert_eq!(ray.dir, volley_direction(sim.combat_ecs_pos(i as usize), sim.combat_ecs_pos(1)));
                }
                if let Some(words) = ranges.get(k) {
                    let mut expected = Vec::new();
                    hearing_range(&sim.combat.listener_blocks, pos, origin, &mut expected);
                    assert_eq!(words, &expected);
                }
            }
        }
    }

    #[test]
    fn crowd_volley_and_blocked_alternates_match_serial_order() {
        if !combat_assets_available() {
            return;
        }
        let run = |width| {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(width).build().unwrap();
            pool.install(|| {
                let mut sim = tactical_test_world(CROWD_MIN + 1, true);
                let y = sim.nav_y_offset;
                for agent in &mut sim.agents {
                    agent.combat.alive = false;
                }
                for target in [1, 3] {
                    sim.agents[target].combat.alive = true;
                }
                place_agent(&mut sim, 1, 8., y, 2.);
                place_agent(&mut sim, 3, 10., y, -2.);
                // 257 requests exercise a partial four-ray lane and leave
                // enough quota for the alternate targets behind the wall.
                let shooters = (0..514).step_by(2);
                for i in shooters.clone() {
                    place_agent(&mut sim, i, 0., y, 0.);
                    sim.agents[i].combat.alive = true;
                    sim.agents[i].combat.los_candidate = Some(1);
                }
                let mut scan = TickCounters::default();
                sim.combat_sensors(0, &mut scan);
                assert_eq!(!sim.combat.alternate_los.is_empty(), width > 1);
                for i in shooters.clone() {
                    assert_eq!(sim.agents[i].combat.target, Some(3));
                    arm_fire_step(&mut sim, i, 3, 30, test_weapon(45., 100., 1., 1));
                }
                begin_combat_tick(&mut sim, 1);
                let mut fire = TickCounters::default();
                sim.combat_fire(1, &mut fire);
                assert_eq!((fire.shots, fire.deaths, fire.combat_los), (1, 1, 1));
                assert_eq!(sim.agents[0].combat.ammo, 29);
                let ammo = shooters.map(|i| sim.agents[i].combat.ammo).collect::<Vec<_>>();
                (scan.combat_los, scan.combat_los_blocked, scan.ray_hits, ammo, sim.combat.los_budget)
            })
        };
        let serial = run(1);
        assert_eq!(serial, run(4));
        assert_eq!(serial, run(8));
    }

    #[test]
    fn tactical_index_preserves_support_priority_and_drops_expired_slots() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = tactical_test_world(CROWD_MIN + 3, false);
        let y = sim.nav_y_offset;
        let mut counts = TickCounters::default();
        for slot in [0, CROWD_CHUNK, CROWD_MIN + 2] {
            place_agent(&mut sim, slot, 0., y, 0.);
            sim.agents[slot].squad = Some(0);
            sim.agents[slot].combat.target = Some(1);
            if slot != 0 {
                sim.combat_apply_position_fire(slot, 1, 9);
            }
        }
        sim.tick = 10;
        let pool = rayon::ThreadPoolBuilder::new().num_threads(3).build().unwrap();
        pool.install(|| sim.combat_tactics(10, &mut counts));
        assert_eq!(sim.agents[0].combat.maneuver.unwrap().support, Some(CROWD_CHUNK as u32));
        assert_eq!(sim.combat.tactical_slots.iter().flatten().copied().collect::<Vec<_>>(),
            [CROWD_CHUNK, CROWD_MIN + 2]);

        sim.agents[CROWD_CHUNK].combat.supporting_until = 11;
        sim.agents[CROWD_MIN + 2].combat.supporting_until = 11;
        sim.tick = 11;
        pool.install(|| sim.combat_tactics(11, &mut counts));
        assert!(sim.agents[0].combat.maneuver.is_none());
        assert_eq!(sim.combat.tactical_slots.iter().flatten().copied().collect::<Vec<_>>(), [0]);
    }

    #[test]
    fn post_volley_reactions_match_across_workers_and_partial_blocks() {
        if !combat_assets_available() {
            return;
        }
        let run = |width| {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(width).build().unwrap();
            pool.install(|| {
                let mut sim = tactical_test_world(CROWD_MIN + 1, false);
                let slots = [0, CROWD_CHUNK, CROWD_MIN];
                let y = sim.nav_y_offset;
                for i in slots {
                    place_agent(&mut sim, i, 0., y, 0.);
                }
                begin_combat_tick(&mut sim, 3);
                for i in slots {
                    sim.agents[i].combat.ammo = 0;
                    sim.combat_acquire(i, 1, 3, &mut TickCounters::default());
                }
                sim.brains.set_tier(CROWD_CHUNK, Tier::Offline);
                sim.combat_reactions(3);
                assert_eq!(
                    sim.combat.reaction_slots.iter().flatten().map(|r| r.slot).collect::<Vec<_>>(),
                    [0, CROWD_MIN]
                );
                let plans = slots.map(|i| sim.brains.brain(i).unwrap().plan.clone());
                sim.combat_reactions(4);
                assert!(sim.combat.reaction_slots.iter().all(Vec::is_empty));
                plans
            })
        };
        assert_eq!(run(1), run(4));
    }

    #[test]
    fn reaction_respects_healing_orders_and_empty_magazine() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = tactical_test_world(2, false);
        begin_combat_tick(&mut sim, 3);
        sim.agents[0].combat.ammo = 0;
        sim.combat_acquire(0, 1, 3, &mut TickCounters::default());
        let brain = sim.brains.brain_mut(0).unwrap();
        brain.ws.set_fact(npc::F_LOW_HP);
        sim.combat_reactions(sim.tick);
        assert!(sim.brains.brain(0).unwrap().dirty);
        let brain = sim.brains.brain_mut(0).unwrap();
        brain.ws.clear_fact(npc::F_LOW_HP);
        brain.goal = Some(npc::GOAL_PATROL);
        sim.combat_reactions(sim.tick);
        assert!(sim.brains.brain(0).unwrap().dirty);
        sim.brains.brain_mut(0).unwrap().goal = None;
        sim.combat_reactions(sim.tick);
        let brain = sim.brains.brain(0).unwrap();
        assert!(!brain.dirty);
        assert!(brain.plan.windows(2).any(|p| p == [npc::ACT_RELOAD, npc::ACT_FIRE]));
        assert_eq!(sim.agents[0].combat.ammo, 0);
    }

    #[test]
    fn tactical_cover_is_reserved_and_only_counted_after_arrival() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = tactical_test_world(3, true);
        let mut counts = TickCounters::default();
        for slot in [0, 2] {
            sim.agents[slot].combat.last_attacker = Some(1);
            sim.agents[slot].combat.retreating = true;
        }
        sim.combat_tactics(0, &mut counts);
        sim.combat_tactics(2, &mut counts);
        let assignment = sim.agents[0].combat.maneuver.expect("reserve protected position");
        assert!(sim.agents[2].combat.maneuver.is_none());
        assert_eq!(sim.agents[0].combat.cover_until_tick, 0);
        assert_eq!(sim.combat.covers, 0);
        assert!(sim.combat_velocity(0, Vec3::ZERO).z > 0.0);

        let p = assignment.destination;
        place_agent(&mut sim, 0, p.x, p.y, p.z);
        sim.tick = 3;
        sim.combat_tactics(3, &mut counts);
        assert_eq!(sim.agents[0].combat.cover_until_tick, 3 + sim.combat.timing.cover_ticks);
        assert_eq!(sim.combat.covers, 1);
        assert_eq!(sim.combat_velocity(0, Vec3::ZERO), Vec3::ZERO);
        let bytes = sim.encode_combat_section(false).unwrap();
        let snapshot = sim.decode_combat_section(Some(&bytes), 3, |_| false).unwrap().unwrap();
        assert_eq!(snapshot.states[0].maneuver.unwrap().destination, p);
        assert_eq!(snapshot.states[0].cover_until_tick, 3 + sim.combat.timing.cover_ticks);

        let bytes = sim.encode_combat_section(true).unwrap();
        let archived = sim.decode_combat_section(Some(&bytes), 3, |_| false).unwrap().unwrap();
        assert!(archived.states[0].maneuver.is_none());
        assert_eq!(archived.states[0].cover_until_tick, 0);
        assert!(sim.agents[0].combat.maneuver.is_some());
    }

    #[test]
    fn tactical_cover_released_on_death_travel_and_replan() {
        if !combat_assets_available() {
            return;
        }
        let releases: [fn(&mut WorldSim, &mut TickCounters); 4] = [
            |sim, counts| sim.combat_kill(0, 1, counts),
            |sim, _| assert_eq!(sim.export_party(0).unwrap().len(), 1),
            |sim, _| sim.combat_drop_target(0, true),
            |sim, counts| sim.combat_acquire_contact(0, 3, 2, counts),
        ];
        for release in releases {
            let mut sim = tactical_test_world(4, true);
            sim.agents[0].combat.target = Some(1);
            for slot in [0, 2] {
                sim.agents[slot].combat.last_attacker = Some(1);
                sim.agents[slot].combat.retreating = true;
            }
            let mut counts = TickCounters::default();
            sim.combat_tactics(0, &mut counts);
            let cover = sim.agents[0].combat.maneuver.expect("first owner reserves cover");
            let p = cover.destination;
            place_agent(&mut sim, 0, p.x, p.y, p.z);
            sim.tick = 2;
            sim.combat_tactics(2, &mut counts);
            assert_ne!(sim.agents[0].combat.cover_until_tick, 0);
            assert!(sim.agents[2].combat.maneuver.is_none());

            release(&mut sim, &mut counts);
            assert!(sim.agents[0].combat.maneuver.is_none());
            assert_eq!(sim.agents[0].combat.cover_until_tick, 0);
            sim.combat_tactics(2, &mut counts);
            let next = sim.agents[2].combat.maneuver.expect("waiting NPC can reserve cover");
            assert_eq!(next.destination, p);
        }
    }

    #[test]
    #[ignore = "requires Factory assets"]
    fn real_factory_zone_modes() {
        use gwe_configs::zone_tactics::{Mode,Policy};
        let profile = Policy::parse(include_str!("../../../plans/zone-tactics/zone_tactics.ltx"),60).unwrap();
        let ticks = std::env::var("GWE_ZONE_TICKS").map_or(240, |value| {
            value.parse::<usize>().expect("GWE_ZONE_TICKS must be a positive tick count")
        });
        assert!(ticks > 0);
        let pending_flanks = |sim: &WorldSim| {
            sim.agents.iter().filter(|a| a.combat.maneuver.is_some_and(|m| m.support.is_some())).count() as u64
        };
        let mut reference = None;
        let mut observed = None;
        let mut warmup = None;
        let mut spawn = None;
        let mut cases = vec![
            (Mode::Off, true, true),
            (Mode::Observe, true, true),
            (Mode::Combat, true, true),
        ];
        // Diagnostic controls only. Never change the installed player profile.
        if std::env::var_os("GWE_ZONE_CONTROLS").is_some() {
            cases.extend([(Mode::Combat, true, false), (Mode::Combat, false, true)]);
        }
        // Change the starting mode between repetitions to separate mode
        // cost from CPU warm-up and concurrent jobs on the machine.
        if let Ok(rotation) = std::env::var("GWE_ZONE_ROTATE") {
            let count = cases.len();
            cases.rotate_left(rotation.parse::<usize>().unwrap() % count);
        }
        for (mode, coordinate, guard_allies) in cases {
            let mut sim = WorldSim::new(&SimConfig {
                root: std::env::var("GWE_ROOT").unwrap(),
                level: "factory".into(),
                agents: 1000,
                combat: true,
                hz: 60,
                nav_budget_us: 0,
                plan_budget_us: 0,
                ..Default::default()
            })
            .unwrap();
            let start = sim.snapshot();
            assert_eq!(start.len(), 1000);
            if let Some(expected) = &spawn {
                assert_eq!(&start, expected);
            } else {
                println!(
                    "zone seed={:#018x} agents={} first_spawn={:?}",
                    sim.spawn_seed,
                    start.len(),
                    start[0]
                );
                spawn = Some(start);
            }
            let matched = std::env::var_os("GWE_ZONE_MATCHED").is_some();
            sim.combat.zone_policy = Some(if matched {
                Policy {mode: Mode::Off, ..profile}
            } else {
                Policy {mode, coordinate, guard_allies, ..profile}
            });
            for _ in 0..30 {sim.tick();}
            if matched {
                let start = sim.snapshot();
                if let Some(expected) = &warmup {
                    assert_eq!(&start, expected);
                } else {
                    warmup = Some(start);
                }
            }
            sim.combat.zone_policy = Some(Policy {mode, coordinate, guard_allies, ..profile});
            // Deterministic detached squads of up to twelve allies with a shared first contact.
            let mut teams = std::collections::BTreeMap::new();
            for agent in &mut sim.agents {
                if let Some(t) = agent.combat.target {
                    let count = teams.entry((t,agent.combat.team)).or_insert(0u32);
                    agent.squad = Some(t*2048 + u32::from(agent.combat.team)*1024 + *count/12);
                    *count += 1;
                }
            }
            sim.combat.tactics_metrics = Some(TacticsMetrics::default());
            sim.reset_stats();
            let initial_pending = pending_flanks(&sim);
            let mut elapsed = Vec::with_capacity(ticks);
            for _ in 0..ticks {
                let t = std::time::Instant::now();
                sim.tick();
                elapsed.push(t.elapsed().as_micros());
            }
            elapsed.sort_unstable();
            let counts = sim.zone_tactics_counts();
            let m = sim.combat.tactics_metrics.as_ref().unwrap();
            let mut delays = m.resumed_ticks.clone();
            delays.sort_unstable();
            let p95 = delays.get((delays.len() * 95).div_ceil(100).saturating_sub(1));
            println!("zone resume={} p95_ticks={p95:?} switched={} pending={}", delays.len(), m.switched, m.blocked_since.len());
            let percentile = |p: usize| elapsed[(ticks * p).div_ceil(100) - 1];
            let pending = pending_flanks(&sim);
            println!("zone mode={mode:?} ticks={ticks} p50_us={} p95_us={} groups_pairs_rejected_committed={counts:?} held_fire={}", percentile(50), percentile(95), m.held_fire);
            println!("zone flank_assignments={} initial_pending={initial_pending} flank_arrivals={} pending_flanks={pending} cancellations={:?}",
                m.flank_assignments, m.flank_arrivals, m.flank_cancellations);
            assert_eq!(initial_pending + m.flank_assignments,
                m.flank_arrivals + pending + m.flank_cancellations.values().sum::<u64>());
            let (sensors, fire) = sim.combat_phase_avg_ms();
            println!("zone coordinate={coordinate} guard={guard_allies} sensors_ms={sensors:.4} fire_ms={fire:.4} shots={} los={} p99_us={}",
                sim.counters.shots, sim.counters.combat_los, percentile(99));
            let state = (sim.snapshot(),sim.agents.iter().map(|a| (a.combat.alive,a.combat.target,a.combat.ammo)).collect::<Vec<_>>());
            match mode {
                Mode::Off => {assert_eq!(counts,[0;4]); reference=Some(state);}
                Mode::Observe => {observed = Some(state); assert_eq!(counts[3],0); assert!(counts[0]>0);}
                Mode::Combat if !coordinate => assert_eq!(counts, [0; 4]),
                Mode::Combat => {assert!(counts[1]>0); assert_eq!(counts[1],counts[2]+counts[3]);}
            }
        }
        assert_eq!(observed, reference);
    }

    #[test]
    fn lane_step_is_local_to_the_held_tick() {
        use gwe_configs::zone_tactics::{Mode, Policy};
        if !combat_assets_available() { return; }
        let mut sim = tactical_test_world(3, false);
        let mut p = Policy::parse(include_str!("../../../plans/zone-tactics/zone_tactics.ltx"), 60).unwrap();
        p.mode = Mode::Combat;
        sim.combat.zone_policy = Some(p);
        sim.agents[0].squad = Some(7);
        sim.agents[0].combat.target = Some(1);
        begin_combat_tick(&mut sim, 3);
        sim.try_lane_step(0, 1, 3, 0, &mut TickCounters::default());
        assert!(sim.combat_velocity(0, Vec3::ZERO).z > 0.);
        sim.tick = 4;
        assert_eq!(sim.combat_velocity(0, Vec3::ZERO).z, 0.);
    }

    #[test]
    fn zone_mutant_cone_respects_floor_distance_and_weapon_range() {
        let covers = WorldSim::mutant_backstop;
        assert!(covers(8., 14., 1., 0., 80.));
        assert!(!covers(8., 14., 4., 0., 80.));
        assert!(!covers(8., 14., 0., 2.5, 80.));
        assert!(!covers(8., 14., 0., 0., 12.));
        assert!(!covers(8., 28.1, 0., 0., 80.));
        assert!(!covers(8., 7., 0., 0., 80.));
    }

    #[test]
    fn zone_fire_checks_allies_only_on_the_actual_segment() {
        use gwe_configs::zone_tactics::{Mode, Policy};
        if !combat_assets_available() { return; }
        let mut sim = tactical_test_world(3, false);
        let mut policy = Policy::parse(include_str!("../../../plans/zone-tactics/zone_tactics.ltx"), 60).unwrap();
        sim.agents[0].squad = Some(7);
        sim.agents[2].combat.team = sim.agents[0].combat.team;
        let y = sim.nav_y_offset;
        for (x, height, z, blocked) in [(4.,0.,0.,true),(4.,0.,0.2,true),(4.,0.,-0.2,true),(4.,3.,0.,false),
            (9.,0.,0.,false),(4.,0.,0.6,false),(-1.,0.,0.,false)] {
            place_agent(&mut sim, 2, x, y + height, z);
            begin_combat_tick(&mut sim, 1);
            for mode in [Mode::Off, Mode::Observe, Mode::Combat] {
                policy.mode = mode;
                sim.combat.zone_policy = Some(policy);
                let side = sim.blocked_lane_side(0, 1);
                assert_eq!(side.is_some(), blocked && mode == Mode::Combat);
                if blocked && z != 0. && mode == Mode::Combat {
                    assert_eq!(side, Some(-z.signum() as i8));
                }
            }
        }
    }

    #[test]
    fn zone_fire_rechecks_the_lane_and_resumes_on_the_first_clear_attempt() {
        use gwe_configs::zone_tactics::{Mode, Policy};
        if !combat_assets_available() {
            return;
        }
        let mut sim = tactical_test_world(4, false);
        let mut policy = Policy::parse(include_str!("../../../plans/zone-tactics/zone_tactics.ltx"), 60).unwrap();
        policy.mode = Mode::Combat;
        sim.combat.zone_policy = Some(policy);
        sim.agents[0].squad = Some(7);
        for i in [2, 3] {
            sim.agents[i].combat.team = sim.agents[0].combat.team;
        }
        arm_fire_step(&mut sim, 0, 1, 3, test_weapon(45., 10., 0., 1));
        sim.combat_mark_covering_fire(0, 0);
        assert!(sim.agents[0].combat.supporting_until > 0);
        let y = sim.nav_y_offset;
        for (tick, z2, z3, shots) in [(1, 0., 2., 0), (2, 0., 2., 0), (3, 2., 0., 0), (4, 2., 2., 1)] {
            place_agent(&mut sim, 2, 2., y, z2);
            place_agent(&mut sim, 3, 6., y, z3);
            begin_combat_tick(&mut sim, tick);
            let mut counters = TickCounters::default();
            sim.combat_fire(tick, &mut counters);
            assert_eq!(counters.shots, shots);
            assert_eq!(sim.agent_ammo(0), if shots == 0 { 3 } else { 2 });
            let support = sim.agents[0].combat.supporting_until;
            if shots == 0 {
                assert_eq!(support, 0);
            } else {
                assert!(support > tick);
            }
        }
    }

    #[test]
    #[ignore = "requires installed Factory and labx8"]
    fn p2zt_party_save_travel_does_not_duplicate_members() {
        use gwe_configs::zone_tactics::{Mode, Policy};
        let cfg = |level: &str| SimConfig {
            root: std::env::var("GWE_TEST_ROOT").unwrap(),
            level: level.into(),
            agents: 8,
            combat: true,
            hz: 60,
            ..Default::default()
        };
        let src = cfg("factory");
        let dst = cfg("labx8");
        let mut policy = Policy::parse(include_str!("../../../plans/zone-tactics/zone_tactics.ltx"), 60).unwrap();
        policy.mode = Mode::Combat;
        let mut source = WorldSim::new(&src).unwrap();
        source.combat.zone_policy = Some(policy);
        source.form_travel_party(&[0, 2]).unwrap();
        source.armament.travellers.insert(0, armament::NpcRank::Veteran);
        source.tick();
        let mut source = WorldSim::from_snapshot(&src, &source.save_snapshot().unwrap()).unwrap();
        source.combat.zone_policy = Some(policy);
        source.advance_offline(60).unwrap();
        assert_eq!(source.party_size(0), Ok(2));
        let members = source.export_party(0).unwrap();
        assert!(source.export_party(0).is_err());
        let check = RouteFileCheck::read(&src.root, &src.level, || false).unwrap();
        let source_archive = source.travel_snapshot(check).unwrap();
        let mut dest = WorldSim::new(&dst).unwrap();
        dest.combat.zone_policy = Some(policy);
        dest.reserve_travel_slots(4).unwrap();
        let p = dest.agent_position(1).unwrap();
        let slots = dest.import_party(&members, [p.x, p.y - spawn_layout::CAPSULE_CENTER, p.z]).unwrap();
        assert_eq!(slots.len(), 2);
        assert_eq!(dest.npc_rank(slots[0]), Some(armament::NpcRank::Veteran));
        assert_eq!(dest.npc_rank(slots[1]), None);
        let mut restored = WorldSim::from_snapshot(&dst, &dest.save_snapshot().unwrap()).unwrap();
        restored.combat.zone_policy = Some(policy);
        assert_eq!(restored.npc_rank(slots[0]), Some(armament::NpcRank::Veteran));
        assert_eq!(restored.npc_rank(slots[1]), None);
        for &slot in &slots {
            assert_eq!(restored.party_size(slot), Ok(2));
            assert!(restored.agents[slot].combat.maneuver.is_none());
            assert_eq!(restored.agents[slot].combat.target, None);
        }
        restored.tick();
        let mut old = WorldSim::from_snapshot(&src, &source_archive).unwrap();
        old.combat.zone_policy = Some(policy);
        old.advance_offline(60).unwrap();
        old.tick();
        assert!(old.agent_removed(0) && old.agent_removed(2));
        assert!(old.escort_packets().unwrap().is_empty());
    }

    #[test]
    fn zone_field_rejects_out_of_range_covering_shot() {
        use gwe_configs::zone_tactics::{Mode, Policy, WeaponClass};
        if !combat_assets_available() { return; }
        let profile = include_str!("../../../plans/zone-tactics/zone_tactics.ltx");
        for (primary, weapon, equipped) in [
            (7., 35., None),
            (65., 7., None),
            (65., 35., Some(WeaponProfile { class: WeaponClass::Pistol, fire_distance: None })),
            (65., 35., Some(WeaponProfile { class: WeaponClass::Sniper, fire_distance: Some(7.) })),
        ] {
            let mut sim = tactical_test_world(3, false);
            sim.combat.zone_policy = Some(Policy {
                mode: Mode::Combat, interval: 1, primary_range: primary, pistol_range: 7.,
                ..Policy::parse(profile, 60).unwrap()
            });
            for i in [0, 2] {
                sim.agents[i].squad = Some(0);
                sim.agents[i].combat.target = Some(1);
            }
            sim.combat_apply_position_fire(2, 1, 9);
            sim.combat.weapons[2].range = weapon;
            let (_, generation) = sim.agent_identity(2).unwrap();
            assert!(sim.set_npc_tactical_weapon(2, generation, equipped));
            sim.tick = 10;
            sim.combat_tactics(10, &mut TickCounters::default());
            assert_eq!(sim.zone_tactics_counts()[1], 0);
        }
    }

    fn extra_test_policy() -> ZonePolicy {
        let profile = include_str!("../../../plans/zone-tactics/zone_tactics.ltx");
        ZonePolicy {
            mode: gwe_configs::zone_tactics::Mode::Combat,
            extra_enabled: true,
            wound_survival: 1.0,
            ..ZonePolicy::parse(profile, 60).unwrap()
        }
    }

    #[test]
    fn extra_torso_survival_does_not_repeat_or_apply_to_head_and_physics() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(4);
        sim.combat.zone_policy = Some(extra_test_policy());
        let survived = sim.apply_net_damage(0, 1000.0).unwrap();
        assert!(!survived.killed && survived.hp_after > 0.0);
        assert!(sim.agent_downed(0) && sim.agent_alive(0));
        assert!(sim.apply_net_damage(0, 1000.0).unwrap().killed);
        assert!(!sim.agent_downed(0) && !sim.agent_alive(0));
        assert!(sim.apply_net_damage(0, 1000.0).is_none());
        assert_eq!(sim.combat_hp_after_damage(1, 100.0, 1000.0, Some((8, true))), 0.0);
        assert!(!sim.agents[1].combat.extra.downed);
        assert!(sim.apply_physics_damage(2, 1000.0).unwrap().killed);
        sim.combat.zone_policy.as_mut().unwrap().extra_enabled = false;
        assert!(sim.apply_net_damage(3, 1000.0).unwrap().killed);
    }

    #[test]
    fn extra_finish_reservation_survives_snapshot_and_releases_on_new_contact() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(4);
        sim.combat.zone_policy = Some(extra_test_policy());
        place_agent(&mut sim, 0, 0., TEST_Y, 0.);
        place_agent(&mut sim, 1, 4., TEST_Y, 0.);
        place_agent(&mut sim, 2, 5., TEST_Y, 0.);
        begin_combat_tick(&mut sim, 4);
        assert!(!sim.apply_net_damage(1, 80.0).unwrap().killed);
        sim.agents[0].combat.target = Some(1);
        sim.agents[2].combat.target = Some(1);
        assert!(sim.extra_claim_finish(0, 1, 4));
        assert!(!sim.extra_claim_finish(2, 1, 4));
        let bytes = sim.encode_combat_section(false).unwrap();
        let snapshot = sim.decode_combat_section(Some(&bytes), 4, |_| false).unwrap().unwrap();
        assert!(snapshot.states[1].extra.downed);
        sim.agents[1].combat.extra = snapshot.states[1].extra.clone();
        assert!(sim.agent_downed(1) && sim.agent_alive(1));
        assert!(!sim.extra_claim_finish(2, 1, 4));
        sim.agents[0].combat.target = Some(3);
        assert!(sim.extra_claim_finish(2, 1, 4));
        let bytes = sim.encode_combat_section(true).unwrap();
        let archive = sim.decode_combat_section(Some(&bytes), 4, |_| false).unwrap().unwrap();
        sim.agents[1].combat.extra = archive.states[1].extra.clone();
        assert!(sim.extra_claim_finish(0, 1, 4));
    }

    #[test]
    fn extra_finish_admission_uses_walk_march_and_combat_distances() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(4);
        sim.combat.zone_policy = Some(extra_test_policy());
        place_agent(&mut sim, 0, 0., TEST_Y, 0.);
        place_agent(&mut sim, 1, 50., TEST_Y, 0.);
        place_agent(&mut sim, 2, 20., TEST_Y, 0.);
        begin_combat_tick(&mut sim, 4);
        assert!(sim.apply_net_damage(1, 80.0).is_some());
        sim.agents[2].order.source = OrderSource::Alife;
        sim.agents[2].order.active = true;
        assert!(!sim.extra_claim_finish(2, 1, 4), "march is limited to 25 m");
        sim.agents[2].combat.target = Some(1);
        assert!(!sim.extra_claim_finish(2, 1, 4), "combat is limited to 15 m");
        assert!(sim.extra_claim_finish(0, 1, 4), "walking can begin the approach from 50 m");
        assert_eq!(WorldSim::extra_finish_range(&sim.combat, &sim.agents[1].combat, 65.), 15.);
    }

    #[test]
    fn extra_medkit_reserve_recovers_once_per_incarnation() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(1);
        sim.combat.zone_policy = Some(extra_test_policy());
        sim.extra_issue_medkits(1);
        let mut counters = TickCounters::default();
        assert!(!sim.apply_net_damage(0, 80.0).unwrap().killed);
        for tick in 1..600 {
            sim.extra_recover_wounded(tick, &mut counters);
        }
        assert!(!sim.agents[0].combat.extra.downed);
        assert_eq!(counters.heals, 1);
        assert!(!sim.extra_allow_heal(0));
        assert!(sim.remove_agent(0));
        assert!(sim.respawn_agent(0, None));
        sim.extra_issue_medkits(600);
        assert!(sim.extra_allow_heal(0));
    }

    #[test]
    fn extra_ally_aid_consumes_donors_medkit_and_survives_reload() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(3);
        sim.combat.zone_policy = Some(extra_test_policy());
        sim.physics = RapierPhysicsWorld::new();
        place_agent(&mut sim, 0, 0., TEST_Y, 0.);
        place_agent(&mut sim, 1, 0.5, TEST_Y, 0.);
        place_agent(&mut sim, 2, 1.5, TEST_Y, 0.);
        begin_combat_tick(&mut sim, 1);
        sim.extra_issue_medkits(1);
        let carried = sim.encode_combat_section(false).unwrap();
        let state = sim.decode_combat_section(Some(&carried), 1, |_| false).unwrap().unwrap();
        sim.apply_combat_snapshot(state);
        assert!(sim.extra_allow_heal(0));
        sim.extra_finish_heal(0);
        assert!(!sim.apply_net_damage(0, 80.0).unwrap().killed);

        let aid_tick = 1 + sim.combat.timing.heal_safe_ticks;
        begin_combat_tick(&mut sim, aid_tick);
        let mut counters = TickCounters::default();
        sim.extra_recover_wounded(aid_tick, &mut counters);
        assert!(sim.agent_downed(0));
        assert!(sim.combat_hp(0) > 20.0);
        assert!(!sim.extra_allow_heal(2), "the local ally used its own medkit");
        assert!(sim.extra_allow_heal(1), "the enemy kept its medkit");

        let healing = sim.encode_combat_section(true).unwrap();
        let state = sim.decode_combat_section(Some(&healing), aid_tick, |_| false).unwrap().unwrap();
        sim.apply_combat_snapshot(state);
        for tick in aid_tick + 1..aid_tick + 600 {
            sim.extra_recover_wounded(tick, &mut counters);
        }
        assert!(!sim.agent_downed(0));
        assert_eq!(counters.heals, 1);
        assert!(!sim.extra_allow_heal(0));
        assert!(!sim.extra_allow_heal(2));
    }

    #[test]
    fn zone_equipped_weapon_updates_for_current_generation_only() {
        use gwe_configs::zone_tactics::WeaponClass;
        if !combat_assets_available() { return; }
        let mut sim = combat_test_world(1);
        let profile = include_str!("../../../plans/zone-tactics/zone_tactics.ltx");
        let policy = ZonePolicy::parse(profile, 60).unwrap();
        let (_, generation) = sim.agent_identity(0).unwrap();
        sim.combat.weapons[0].range = 100.;
        let pistol = WeaponProfile { class: WeaponClass::Pistol, fire_distance: None };
        let sniper = WeaponProfile { class: WeaponClass::Sniper, fire_distance: None };
        assert_eq!(sim.zone_fire_range(0, policy), 65.);
        assert!(sim.set_npc_tactical_weapon(0, generation, Some(pistol)));
        assert_eq!(sim.zone_fire_range(0, policy), 35.);
        assert!(sim.set_npc_tactical_weapon(0, generation, Some(sniper)));
        assert_eq!(sim.zone_fire_range(0, policy), 90.);
        assert!(sim.set_npc_tactical_weapon(0, generation, None));
        assert_eq!(sim.zone_fire_range(0, policy), 65.);
        assert!(sim.set_npc_tactical_weapon(0, generation, Some(pistol)));
        assert!(sim.remove_agent(0));
        assert!(!sim.set_npc_tactical_weapon(0, generation, Some(sniper)));
        assert!(sim.respawn_agent(0, None));
        assert!(!sim.set_npc_tactical_weapon(0, generation, Some(sniper)));
        assert_eq!(sim.zone_fire_range(0, policy), 65.);
    }

    #[test]
    fn zone_roles_observe_without_orders_and_commit_only_with_support() {
        use gwe_configs::zone_tactics::{Mode, Policy};
        if !combat_assets_available() { return; }
        let profile = include_str!("../../../plans/zone-tactics/zone_tactics.ltx");
        let mut policy = Policy::parse(profile,60).unwrap();
        policy.interval = 1;
        let run = |mode| {
            let mut sim = tactical_test_world(3, false);
            sim.combat.zone_policy = Some(Policy {mode, ..policy});
            for i in [0,2] {
                sim.agents[i].squad = Some(0);
                sim.agents[i].combat.target = Some(1);
            }
            let mut counters = TickCounters::default();
            sim.combat_tactics(0, &mut counters);
            assert_eq!(sim.zone_tactics_counts(), [0;4]);
            sim.combat_apply_position_fire(2, 1, 9);
            sim.tick = 10;
            sim.combat_tactics(10, &mut counters);
            sim
        };
        let off = run(Mode::Off);
        let observe = run(Mode::Observe);
        assert_eq!(observe.zone_tactics_counts(), [1,1,0,0]);
        assert_eq!(off.snapshot(), observe.snapshot());
        assert_eq!(off.agents[0].combat.maneuver.map(|m| m.support), observe.agents[0].combat.maneuver.map(|m| m.support));
        let mut combat = run(Mode::Combat);
        assert_eq!(combat.zone_tactics_counts(), [1,1,0,1]);
        assert_eq!(combat.agents[0].combat.maneuver.unwrap().support,Some(2));
        combat.forget_combat_agent(2);
        assert!(combat.agents[0].combat.maneuver.is_none());
    }

    #[test]
    fn zone_command_prefers_live_leader_then_rank_without_masking_fresh_fire() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = tactical_test_world(5, false);
        sim.armament.travellers.insert(2, armament::NpcRank::Veteran);
        let id = sim.agents[4].id;
        let generation = sim.agents[4].generation;
        sim.alife_squad_last_leader = vec![(id, generation)];
        assert!(sim.prefer_support(0, 4, 2));
        sim.alife_squad_last_leader[0].1 = generation.wrapping_add(1);
        assert!(sim.prefer_support(0, 2, 4));
        sim.agents[4].combat.supporting_until = 100;
        assert!(sim.prefer_support(0, 4, 2));
    }

    #[test]
    fn zone_fresh_covering_fire_wakes_squad_with_older_support() {
        use gwe_configs::zone_tactics::{Mode, Policy};
        if !combat_assets_available() {
            return;
        }
        let mut sim = tactical_test_world(5, false);
        sim.combat.zone_policy = Some(Policy {
            mode: Mode::Combat,
            interval: 90,
            ..Policy::parse(include_str!("../../../plans/zone-tactics/zone_tactics.ltx"), 60).unwrap()
        });
        let y = sim.nav_y_offset;
        place_agent(&mut sim, 4, 0., y, 0.);
        for slot in [0, 2, 4] {
            sim.agents[slot].squad = Some(1);
            sim.agents[slot].combat.target = Some(1);
        }

        sim.combat_apply_position_fire(2, 1, 9);
        begin_combat_tick(&mut sim, 10);
        let mut counters = TickCounters::default();
        sim.combat_tactics(10, &mut counters);
        assert!(sim.agents[0].combat.maneuver.is_none());

        sim.combat_apply_position_fire(4, 1, 11);
        begin_combat_tick(&mut sim, 11);
        sim.combat_tactics(11, &mut counters);
        assert_eq!(sim.agents[0].combat.maneuver.unwrap().support, Some(4));
    }

    #[test]
    fn zone_scheme_replans_immediately_when_covering_partner_changes_order() {
        use gwe_configs::zone_tactics::{Mode, Policy};
        if !combat_assets_available() { return; }
        let mut sim = tactical_test_world(5, false);
        let mut policy = Policy::parse(
            include_str!("../../../plans/zone-tactics/zone_tactics.ltx"), 60,
        ).unwrap();
        policy.mode = Mode::Combat;
        sim.combat.zone_policy = Some(policy);
        let mut counters = TickCounters::default();
        for i in [0, 2, 4] {
            sim.agents[i].squad = Some(0);
            sim.agents[i].combat.target = Some(1);
        }
        let y = sim.nav_y_offset;
        place_agent(&mut sim, 4, 0., y, 0.);
        begin_combat_tick(&mut sim, 10);
        sim.combat_apply_position_fire(2, 1, 10);
        sim.combat_apply_position_fire(4, 1, 10);
        sim.combat_tactics(10, &mut counters);
        assert_eq!(sim.agents[0].combat.maneuver.unwrap().support, Some(2));
        sim.agents[2].order.active = true;
        sim.agents[2].order.source = OrderSource::Lua;
        begin_combat_tick(&mut sim, 11);
        sim.combat_tactics(11, &mut counters);
        assert_eq!(sim.agents[0].combat.maneuver.unwrap().support, Some(4));
        assert!(sim.agents[2].combat.maneuver.is_none());
    }

    #[test]
    fn zone_flank_finishes_on_deadline_with_final_turn_reached() {
        use gwe_configs::zone_tactics::{Mode, Policy};
        if !combat_assets_available() {
            return;
        }
        let profile = include_str!("../../../plans/zone-tactics/zone_tactics.ltx");
        for (tick, loses_support) in [(11, false), (11, true), (12, false)] {
            let mut sim = tactical_test_world(3, false);
            sim.combat.zone_policy = Some(Policy {
                mode: Mode::Combat,
                coordinate: true,
                ..Policy::parse(profile, 60).unwrap()
            });
            sim.combat.tactics_metrics = Some(TacticsMetrics::default());
            for slot in [0, 2] {
                sim.agents[slot].squad = Some(0);
                sim.agents[slot].combat.target = Some(1);
            }
            begin_combat_tick(&mut sim, 10);
            sim.combat_apply_position_fire(2, 1, 10);
            let mut counters = TickCounters::default();
            sim.combat_tactics(10, &mut counters);

            let mut maneuver = sim.agents[0].combat.maneuver.expect("coordinated flank");
            let destination = maneuver.destination;
            maneuver.deadline = 11;
            maneuver.turns[0] = destination;
            maneuver.turns_left = 1;
            sim.agents[0].combat.maneuver = Some(maneuver);
            place_agent(&mut sim, 0, destination.x + 0.2, destination.y, destination.z);
            let dt = sim.dt;
            sim.dt = 0.1;
            let displacement = sim.combat_velocity(0, Vec3::ZERO) * sim.dt;
            assert!((displacement.x + 0.2).abs() < 1e-5);
            sim.dt = dt;
            place_agent(&mut sim, 0, destination.x, destination.y, destination.z);
            if loses_support {
                sim.agents[2].combat.supporting_until = 0;
            }
            begin_combat_tick(&mut sim, tick);
            sim.combat_tactics(tick, &mut counters);

            let metrics = sim.combat.tactics_metrics.as_ref().unwrap();
            let reason = if loses_support {
                Some(tactics::FlankEnd::FireExpired)
            } else if tick > maneuver.deadline {
                Some(tactics::FlankEnd::Deadline)
            } else {
                None
            };
            assert_eq!(metrics.flank_arrivals, u64::from(reason.is_none()));
            assert_eq!(metrics.flank_cancellations.keys().copied().next(), reason);
        }
    }

    #[test]
    fn zone_scheme_checks_capsule_clearance_along_route_and_at_destination() {
        if !combat_assets_available() {
            return;
        }
        for (x, z) in [(0.30, 1.0), (0.44, 1.0), (0.0, 2.3)] {
            let mut sim = tactical_test_world(3, false);
            sim.combat.zone_policy = Some(ZonePolicy {
                mode: gwe_configs::zone_tactics::Mode::Combat,
                ..ZonePolicy::parse(include_str!("../../../plans/zone-tactics/zone_tactics.ltx"), 60)
                    .unwrap()
            });
            sim.physics
                .add_body(
                    &BodyDesc::static_body(ColliderShape::cuboid(0.08, 2.0, 0.15))
                        .at(Vec3::new(x, sim.nav_y_offset, z)),
                )
                .unwrap();
            sim.physics.step(sim.dt);
            for i in [0, 2] {
                sim.agents[i].squad = Some(0);
                sim.agents[i].combat.target = Some(1);
            }
            begin_combat_tick(&mut sim, 10);
            sim.combat_apply_position_fire(2, 1, 10);
            sim.combat_tactics(10, &mut TickCounters::default());
            assert_eq!(sim.zone_tactics_counts()[1..], [1, 1, 0]);
            assert!(sim.agents[0].combat.maneuver.is_none());
        }
    }

    #[test]
    fn zone_scheme_stuck_route_is_released_and_retry_is_saved() {
        use gwe_configs::zone_tactics::{Mode, Policy};
        if !combat_assets_available() { return; }
        let mut sim = tactical_test_world(3, false);
        let mut policy = Policy::parse(
            include_str!("../../../plans/zone-tactics/zone_tactics.ltx"), 60,
        ).unwrap();
        policy.mode = Mode::Combat;
        policy.stuck_ticks = 2;
        sim.combat.zone_policy = Some(policy);
        for i in [0, 2] {
            sim.agents[i].squad = Some(0);
            sim.agents[i].combat.target = Some(1);
        }
        let mut counters = TickCounters::default();
        begin_combat_tick(&mut sim, 10);
        sim.combat_apply_position_fire(2, 1, 10);
        sim.combat_tactics(10, &mut counters);
        let order = sim.agents[0].combat.maneuver.unwrap();
        let bytes = sim.encode_combat_section(false).unwrap();
        let snapshot = sim.decode_combat_section(Some(&bytes), 10, |_| false).unwrap().unwrap();
        assert_eq!(snapshot.states[0].maneuver.unwrap().pair.unwrap().progress_tick, 10);

        begin_combat_tick(&mut sim, 12);
        sim.combat_tactics(12, &mut counters);
        assert!(sim.agents[0].combat.maneuver.is_none());
        let retry = Some((order.node, 12 + policy.retry_ticks));
        assert_eq!(sim.agents[0].combat.zone_retry, retry);
        let bytes = sim.encode_combat_section(false).unwrap();
        let snapshot = sim.decode_combat_section(Some(&bytes), 12, |_| false).unwrap().unwrap();
        assert_eq!(snapshot.states[0].zone_retry, retry);
    }

    #[test]
    fn tactical_flank_requires_confirmed_covering_fire_and_loses_it_on_removal() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = tactical_test_world(3, false);
        let mut counts = TickCounters::default();
        for slot in [0, 2] {
            sim.agents[slot].squad = Some(0);
            sim.agents[slot].combat.target = Some(1);
        }
        sim.combat_tactics(0, &mut counts);
        assert!(sim.agents[0].combat.maneuver.is_none());

        sim.combat_apply_position_fire(2, 1, 9);
        sim.tick = 10;
        sim.combat_tactics(10, &mut counts);
        assert_eq!(sim.agents[0].combat.maneuver.unwrap().support, Some(2));
        assert_eq!(sim.agents[1].combat.pressure_source, Some(2));
        assert!(sim.agents[1].combat.suppressed_until > 10);
        let shot = TimedStep {
            slot: 0,
            action: npc::ACT_FIRE,
            target: Some((1, 8.)),
            ready_tick: 10,
            fire_ready: false,
        };
        sim.agents[0].combat.timed_action = npc::ACT_FIRE;
        assert_eq!(shot.ongoing_shot(&sim.agents, &sim.combat, 10), None);
        sim.forget_combat_agent(2);
        assert!(sim.agents[0].combat.maneuver.is_none());
        assert_eq!(shot.ongoing_shot(&sim.agents, &sim.combat, 10), Some(1));
        assert!(sim.agents[1].combat.pressure_source.is_none());
    }

    #[test]
    fn zone_cover_checks_a_shared_nav_node_once_per_attempt() {
        use gwe_configs::zone_tactics::{Mode, Policy};
        if !combat_assets_available() {
            return;
        }
        let mut sim = tactical_test_world(2, false);
        sim.combat.zone_policy = Some(Policy {
            mode: Mode::Combat,
            cover_radius: 5.0,
            ..Policy::parse(include_str!("../../../plans/zone-tactics/zone_tactics.ltx"), 60).unwrap()
        });
        sim.agents[0].combat.pressure_source = Some(1);
        sim.agents[0].combat.suppressed_until = 10;
        begin_combat_tick(&mut sim, 0);
        let mut counters = TickCounters::default();
        sim.combat_tactics(0, &mut counters);
        // The samples at z=2 and z=2.5 both resolve to the final node at z=2.
        // Its first protection ray sees open space, so neither sample can win.
        assert!(sim.agents[0].combat.maneuver.is_none());
        assert_eq!(counters.combat_los, 1);
    }

    #[test]
    fn temporary_cover_rechecks_door_geometry_before_probe_interval() {
        use gwe_configs::zone_tactics::{Mode, Policy};

        if !combat_assets_available() {
            return;
        }
        let mut sim = tactical_test_world(2, false);
        sim.combat.zone_policy = Some(Policy {
            mode: Mode::Combat,
            ..Policy::parse(include_str!("../../../plans/zone-tactics/zone_tactics.ltx"), 60).unwrap()
        });
        let y = sim.nav_y_offset;
        place_agent(&mut sim, 0, 0.0, y, 2.0);
        place_agent(&mut sim, 1, 0.0, y, 10.0);
        sim.physics.add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(2.0, 0.75, 0.1))
                .at(Vec3::new(0.0, y - 0.25, 3.0)),
        ).unwrap();
        sim.physics.step(sim.dt);
        sim.agents[0].combat.maneuver = Some(Maneuver {
            destination: Vec3::new(0.0, y, 2.0),
            deadline: 100,
            threat: 1,
            support: None,
            node: 2,
            turns: Default::default(),
            turns_left: 0,
            pair: None,
        });
        sim.agents[0].combat.cover_until_tick = sim.combat.timing.cover_ticks;
        begin_combat_tick(&mut sim, 0);
        sim.combat.tactical_slots = vec![vec![0]];
        let mut counters = TickCounters::default();
        sim.combat_cover_profiles(0, &mut counters);
        assert!(sim.agent_cover_pose(0).is_some());

        let min = [-0.5, y - 0.1, 1.25];
        let max = [0.5, y + 2.0, 1.50];
        assert!(sim.set_interactive_door_passage(1, min, max, false, true));
        assert!(sim.agent_cover_pose(0).is_none());
        sim.tick = 1;
        sim.combat_cover_profiles(1, &mut counters);
        assert!(sim.agent_cover_pose(0).is_none());
        let blocked_rays = counters.raycasts;
        sim.tick = 2;
        sim.combat_cover_profiles(2, &mut counters);
        assert_eq!(blocked_rays, counters.raycasts);

        assert!(sim.set_interactive_door_passage(1, min, max, true, true));
        sim.combat_cover_profiles(2, &mut counters);
        assert_eq!(sim.agent_cover_pose(0).unwrap().since_tick, 2);
        sim.tactical_door_geometry_changed();
        assert!(sim.agent_cover_pose(0).is_none());
        sim.tick = 3;
        sim.combat_cover_profiles(3, &mut counters);
        // The probe was revalidated but the pose did not change.
        assert_eq!(sim.agent_cover_pose(0).unwrap().since_tick, 2);
    }

    #[test]
    fn tactical_long_route_restores_and_stops_at_new_obstacle() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = tactical_test_world(2, false);
        let y = sim.nav_y_offset;
        let nodes: Vec<_> = (0..=8).map(|i| gwe_nav::NodeDef {
            position: [0.0, 0.0, i as f32],
            links: [
                if i > 0 { i - 1 } else { gwe_nav::INVALID_NODE },
                if i < 8 { i + 1 } else { gwe_nav::INVALID_NODE },
                gwe_nav::INVALID_NODE,
                gwe_nav::INVALID_NODE,
            ],
        }).collect();
        sim.nav = sim_snapshot::WorldNav::new(Some(NavGraph::from_nodes(
            1.0, 2.0, [-2.0, -1.0, -2.0], [8.0, 3.0, 10.0], &nodes,
        ).unwrap()));
        sim.physics.add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.25, 2.0, 0.35))
                .at(Vec3::new(4.0, y, 4.0)),
        ).unwrap();
        sim.physics.step(sim.dt);
        sim.agents[0].combat.last_attacker = Some(1);
        sim.agents[0].combat.retreating = true;
        let mut counts = TickCounters::default();
        sim.combat_tactics(0, &mut counts);
        let maneuver = sim.agents[0].combat.maneuver.expect("reserve distant cover");
        assert_eq!(maneuver.destination.z, 8.0);
        let turn = maneuver.next_position();
        assert_eq!(turn.z, 4.0);
        let bytes = sim.encode_combat_section(false).unwrap();
        let snapshot = sim.decode_combat_section(Some(&bytes), 0, |_| false).unwrap().unwrap();
        assert_eq!(snapshot.states[0].maneuver.unwrap().next_position(), turn);

        place_agent(&mut sim, 0, turn.x, turn.y, turn.z);
        assert!(sim.set_door_passage(1, [-0.5, 0.0, 5.0], [0.5, 2.0, 6.0], false));
        sim.combat_tactics(1, &mut counts);
        assert!(sim.agents[0].combat.maneuver.is_none());
        assert_eq!(sim.combat.covers, 0);
    }

    #[test]
    fn tactical_near_miss_is_clipped_and_checks_cover_and_hostility() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = tactical_test_world(7, false);
        let y = sim.nav_y_offset;
        place_agent(&mut sim, 0, 0.0, y, 0.0);
        place_agent(&mut sim, 1, 2.0, y, 0.75);
        place_agent(&mut sim, 2, 2.0, y, 0.25);
        place_agent(&mut sim, 3, 5.0, y, 0.75);
        place_agent(&mut sim, 5, 2.0, y, -0.75);
        place_agent(&mut sim, 6, 2.0, y + 3.0, 0.5);
        sim.agents[6].combat.team = sim.agents[1].combat.team;
        sim.physics.add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.25, 2.0, 0.08))
                .at(Vec3::new(2.0, y, -0.4)),
        ).unwrap();
        sim.physics.step(sim.dt);
        begin_combat_tick(&mut sim, 10);
        let from = Vec3::new(0.0, y + COMBAT_EYE_HEIGHT, 0.0);
        sim.combat_near_miss(0, from, from + Vec3::X * 4.0, None, 10, &mut TickCounters::default());
        assert_eq!(sim.agents[1].combat.pressure_source, Some(0));
        assert!(sim.agents[1].combat.suppressed_until > 10);
        for slot in [2, 3, 5, 6] {
            assert_eq!(sim.agents[slot].combat.pressure_source, None, "slot {slot}");
        }
    }

    #[test]
    #[ignore = "requires real Factory level"]
    fn real_factory_return_to_fire() {
        // Follow the last opponent fired upon even when the brain drops it.
        for agents in [1000, 5000, 10000] {
            let mut sim = WorldSim::new(&SimConfig {
                root: std::env::var("GWE_ROOT").unwrap(),
                level: "factory".into(), agents, combat: true, hz: 60,
                nav_budget_us: 0, plan_budget_us: 0, ..Default::default()
            }).unwrap();
            sim.combat_prepare_scan();
            sim.combat.tactics_metrics = Some(TacticsMetrics {
                last_shot: vec![None; agents], ..Default::default()
            });
            let mut hidden = vec![false; agents];
            let mut pending = vec![None; agents];
            let mut waits = Vec::new();
            let (mut returns, mut lost, mut changed, mut died) = (0, 0, 0, 0);
            for _ in 0..600 {
                let metrics = sim.combat.tactics_metrics.as_ref().unwrap();
                for (i, &shot) in metrics.last_shot.iter().enumerate() {
                    let Some((_, j)) = shot else { continue };
                    if !sim.agents[i].combat.alive || !sim.agents[j].combat.alive {
                        died += usize::from(pending[i].take().is_some());
                        hidden[i] = false;
                        continue;
                    }
                    let pos = |slot| {
                        let p = sim.agent_position(slot).unwrap();
                        Vec3::new(p.x, p.y, p.z)
                    };
                    let (eye, goal) = (pos(i), pos(j));
                    let seen = (eye - goal).length() <= COMBAT_SENSE_RANGE.min(sim.combat.weapons[i].range)
                        && !combat_ray(&sim.physics, eye, goal).1;
                    if seen && hidden[i] {
                        pending[i] = Some((sim.tick, j));
                        returns += 1;
                    } else if !seen {
                        lost += usize::from(pending[i].take().is_some());
                    }
                    hidden[i] = !seen;
                }
                let before = sim.tick;
                sim.tick();
                let metrics = sim.combat.tactics_metrics.as_ref().unwrap();
                for (i, &shot) in metrics.last_shot.iter().enumerate() {
                    if let Some((tick, j)) = shot {
                        if tick != before { continue; }
                        hidden[i] = false;
                        if let Some((start, original)) = pending[i].take() {
                            if j == original { waits.push(tick - start); } else { changed += 1; }
                        }
                    }
                }
            }
            let open = pending.iter().flatten().count();
            assert_eq!(returns, waits.len() + lost + changed + died + open);
            waits.sort_unstable();
            let stats = (!waits.is_empty()).then(|| [50, 95, 99, 100].map(|p| waits[(waits.len() * p).div_ceil(100) - 1]));
            println!("return n={agents} returns={returns} fired={} stats={stats:?} lost={lost} switched={changed} died={died} open={open}", waits.len());
        }
    }

    #[test]
    #[ignore = "requires real Factory level"]
    fn real_factory_first_contact() {
        let root = std::env::var("GWE_ROOT").unwrap();
        for agents in [1000, 5000, 10000] {
            let mut sim = WorldSim::new(&SimConfig {
                root: root.clone(),
                level: "factory".into(),
                agents,
                combat: true,
                hz: 60,
                nav_budget_us: 0,
                plan_budget_us: 0,
                ..Default::default()
            })
            .unwrap();
            sim.combat_prepare_scan();
            // Independent oracle before any brain update. Test all closer
            // hostiles, not just the candidate selected by the AI.
            let mut visible = Vec::new();
            let mut candidates = Vec::new();
            for i in 0..agents {
                if !sim.agents[i].combat.alive || sim.agents[i].removed {
                    continue;
                }
                let pos = sim.combat.pos[i];
                let range = COMBAT_SENSE_RANGE.min(sim.combat.weapons[i].range);
                candidates.clear();
                for j in 0..agents {
                    let d = (pos - sim.combat.pos[j]).length_squared();
                    if d <= range * range
                        && j != i
                        && !sim.agents[j].removed
                        && sim.agents[j].combat.alive
                        && sim.combat_hostile(i, j)
                    {
                        candidates.push((d, j));
                    }
                }
                candidates.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
                if let Some(&(_, j)) = candidates
                    .iter()
                    .find(|&&(_, j)| !combat_ray(&sim.physics, pos, sim.combat.pos[j]).1)
                {
                    visible.push((i, j));
                }
            }
            assert!(!visible.is_empty());
            sim.combat.tactics_metrics = Some(TacticsMetrics {
                first_contact: vec![(None, None); agents],
                ..Default::default()
            });
            let start = sim.tick;
            // Partition pre-shot time without changing the combat simulation.
            let mut waits = vec![[0u64; 6]; agents];
            // Independently follow the initial hostile up to the actual shot.
            // These oracle rays are test-only, outside the mass tick timing run.
            let mut continuous = vec![true; agents];
            let mut switched = vec![false; agents];
            let mut reacquired = vec![None; agents];
            let mut in_view = vec![true; agents];
            for _ in 0..600 {
                let metrics = sim.combat.tactics_metrics.as_ref().unwrap();
                for &(i, original) in &visible {
                    let c = &sim.agents[i].combat;
                    if !c.alive || metrics.first_contact[i].1.is_some() { continue; }
                    let point = |slot| {
                        let p = sim.agent_position(slot).unwrap();
                        Vec3::new(p.x, p.y, p.z)
                    };
                    let (eye, goal) = (point(i), point(original));
                    let seen = sim.agents[original].combat.alive
                        && (eye - goal).length() <= COMBAT_SENSE_RANGE.min(sim.combat.weapons[i].range)
                        && !combat_ray(&sim.physics, eye, goal).1;
                    if seen && !in_view[i] { reacquired[i] = Some(sim.tick); }
                    continuous[i] &= seen;
                    in_view[i] = seen;
                    switched[i] |= c.target.is_some_and(|id| id as usize != original);
                    let stage = if sim.combat_is_panicking(i) { 0 }
                        else if sim.combat_is_healing(i) { 1 }
                        else if c.maneuver.is_some() { 2 }
                        else if let Some(t) = c.target {
                            if sim.combat_pos_dist(i, t as usize) > sim.combat.weapons[i].range { 3 } else { 4 }
                        } else { 5 };
                    waits[i][stage] += 1;
                }
                sim.tick();
            }
            let m = sim.combat.tactics_metrics.take().unwrap();
            let mut acquire = Vec::new();
            let mut fire = Vec::new();
            let mut uninterrupted = Vec::new();
            let mut clear = Vec::new();
            let mut repeat = Vec::new();
            let mut tails = [0; 3];
            let mut slow = [0usize; 6];
            let (mut dead, mut same) = (0, 0);
            for &(i, target) in &visible {
                let (seen, shot) = m.first_contact[i];
                if let Some(t) = seen {
                    acquire.push(t - start);
                }
                if let Some((t, j)) = shot {
                    fire.push(t - start);
                    if j == target && continuous[i] && !switched[i] { clear.push(t - start); }
                    if j == target && in_view[i] {
                        if let Some(again) = reacquired[i] { repeat.push(t - again); }
                    }
                    if t - start >= 120 {
                        tails[if !continuous[i] { 0 } else if switched[i] || j != target { 1 } else { 2 }] += 1;
                    }
                    if waits[i][..3] == [0, 0, 0] { uninterrupted.push(t - start); }
                    if t - start >= 120 {
                        let dominant = (0..6).max_by_key(|&k| waits[i][k]).unwrap();
                        slow[dominant] += 1;
                    }
                    same += usize::from(j == target);
                    assert!(seen.is_some_and(|s| s <= t));
                } else if !sim.agents[i].combat.alive {
                    dead += 1;
                }
            }
            let stats = |v: &mut Vec<u64>| {
                v.sort_unstable();
                [50, 95, 99, 100].map(|p| v[(v.len() * p).div_ceil(100) - 1])
            };
            assert!(!clear.is_empty());
            let again = (!repeat.is_empty()).then(|| stats(&mut repeat));
            println!("visibility n={agents} continuous={} stats={:?} reappeared={} stats={again:?} slow_lost_switched_clear={tails:?}",
                clear.len(), stats(&mut clear), repeat.len());
            println!("delay n={agents} >=120 panic/heal/maneuver/range/engaged/search={slow:?} uninterrupted={} stats={:?}", uninterrupted.len(), stats(&mut uninterrupted));
            assert!(fire.len() * 10 >= visible.len() * 9);
            assert!(stats(&mut fire)[0] <= 30);
            assert!(stats(&mut fire)[1] <= if agents == 1000 { 50 } else { 35 });
            assert!(stats(&mut fire)[2] <= if agents == 1000 { 125 } else { 75 });
            println!("contact n={agents} visible={} acquired={} shot={} same={same} dead_no_shot={dead} alive_no_shot={} acquire={:?} fire={:?}",
                visible.len(),acquire.len(),fire.len(),visible.len()-dead-fire.len(),stats(&mut acquire),stats(&mut fire));
        }
    }

    #[test]
    #[ignore = "requires GWE_ROOT and the real Factory level"]
    fn real_factory_mass_combat_tactics() {
        fn p95(values: &mut [u64]) -> u64 {
            values.sort_unstable();
            values[(values.len() * 95).div_ceil(100) - 1]
        }

        let root = std::env::var("GWE_ROOT").expect("real Factory game root");
        for agents in [1_000, 5_000, 10_000] {
            let mut sim = WorldSim::new(&SimConfig {
                root: root.clone(),
                level: "factory".into(),
                agents,
                combat: true,
                hz: 60,
                nav_budget_us: 0,
                plan_budget_us: 0,
                ..SimConfig::default()
            }).expect("Factory simulation");
            assert!(sim.nav_available());
            assert_eq!(sim.agents.len(), agents);
            for _ in 0..30 {
                sim.tick();
            }
            sim.combat.tactics_metrics = Some(TacticsMetrics::default());
            let mut tick_time = Vec::new();
            let mut peak_routes = 0;
            let mut shots = 0;
            let mut door = None;
            let mut closed_at = None;
            for step in 0..600 {
                if step >= 80 && closed_at.is_none() {
                    let graph = sim.nav.as_ref().unwrap();
                    let edge = sim.agents.iter().find_map(|agent| {
                        if !agent.moving || agent.dest_node.is_none() {
                            return None;
                        }
                        let edge = agent.path.windows(2).nth(agent.path_cursor.saturating_sub(1))?;
                        Some((graph.node_position(edge[0]), graph.node_position(edge[1])))
                    });
                    if let Some((a, b)) = edge {
                        let mid: [f32; 3] = std::array::from_fn(|i| (a[i] + b[i]) * 0.5);
                        let min = [mid[0] - 0.15, mid[1], mid[2] - 0.15];
                        let max = [mid[0] + 0.15, mid[1] + 2.0, mid[2] + 0.15];
                        assert!(sim.set_door_passage(1, min, max, false));
                        closed_at = Some(step);
                        door = Some((min, max));
                    }
                }
                if closed_at.is_some_and(|closed| step == closed + 60) {
                    let (min, max) = door.take().unwrap();
                    assert!(sim.set_door_passage(1, min, max, true));
                }
                let started = std::time::Instant::now();
                shots += sim.tick().shots;
                tick_time.push(started.elapsed().as_micros() as u64);
                peak_routes = peak_routes.max(sim.workload().nav_waiting);
            }
            let detail = sim.avg_phase_detail();
            let phases = sim.avg_phase_times();
            println!("Factory {agents} mean ms: tick={:.3} sensors={:.3} fire={:.3} contacts={:.3} planning={:.3} nav={:.3} movement={:.3}",
                detail.tick_ms, detail.combat_sensors_ms, detail.combat_fire_ms, detail.contacts_ms,
                phases.planning_ms, phases.nav_paths_ms, phases.move_batch_ms);
            let mut m = sim.combat.tactics_metrics.take().unwrap();
            assert!(p95(&mut m.acquire_wait) <= 10, "acquisition delayed for {agents}");
            assert!(p95(&mut m.fire_wait) <= 12, "fire delayed for {agents}");
            assert!(closed_at.is_some() && door.is_none());
            assert!(shots > 0 && sim.combat.squad_alerts > 0);
            assert!(!m.nav_wait.is_empty() && !m.acquire_wait.is_empty() && !m.fire_wait.is_empty());
            println!(
                "Factory {agents}: p95_tick_us={} p95_nav_wait_ticks={} p95_acquire_los_wait_ticks={} p95_fire_wait_ticks={} peak_route_queue={peak_routes} shots={shots} alerts={} maneuvers_assigned={} maneuvers_completed={} maneuver_completion_percent={:.2}",
                p95(&mut tick_time), p95(&mut m.nav_wait), p95(&mut m.acquire_wait),
                p95(&mut m.fire_wait), sim.combat.squad_alerts, m.assigned, m.completed,
                100.0 * m.completed as f64 / m.assigned.max(1) as f64,
            );
        }
    }

    #[test]
    fn perception_reads_live_ecs_and_preserves_dead_slots_and_scan_only_calls() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(2);
        for i in 0..2 {
            place_agent(&mut sim, i, 3., 20., 4.);
            sim.agents[i].point = Vec3::ZERO;
            sim.agents[i].combat.alive = i == 0;
            let entity = sim.agents[i].entity;
            sim.world.get_mut::<Agent>(entity).unwrap().hp = 1.;
            let brain = sim.brains.brain_mut(i).unwrap();
            brain.ws.set_num(npc::N_DIST, 99.);
            brain.ws.set_num(npc::N_HP, 80.);
            brain.ws.clear_fact(npc::F_LOW_HP);
        }
        sim.combat.heal_threshold = 20.;
        sim.combat_prepare_scan();
        assert_eq!(sim.brains.brain(0).unwrap().ws.num(npc::N_DIST), 99.);
        assert_eq!(sim.brains.brain(0).unwrap().ws.num(npc::N_HP), 80.);
        sim.gather_perception::<true>();
        assert_eq!(&sim.combat.scan_alive[..2], &[1, 0]);
        assert_eq!(sim.combat.pos[0], Vec3::new(3., 20., 4.));
        let live = sim.brains.brain(0).unwrap();
        assert_eq!(live.ws.num(npc::N_DIST), 5.);
        assert_eq!(live.ws.num(npc::N_HP), 1.);
        assert!(live.ws.get_fact(npc::F_LOW_HP));
        let dead = sim.brains.brain(1).unwrap();
        assert_eq!(dead.ws.num(npc::N_DIST), 99.);
        assert_eq!(dead.ws.num(npc::N_HP), 80.);
        assert!(!dead.ws.get_fact(npc::F_LOW_HP));
    }

    fn test_weapon(range: f32, damage: f32, hit_chance: f32, interval_ticks: u64) -> Weapon {
        Weapon {
            range,
            damage,
            interval_ticks,
            interval_s: interval_ticks as f32 / 60.0,
            hit_chance,
        }
    }

    /// Gives agent `i` a ready fire step at target `t`.
    fn arm_fire_step(sim: &mut WorldSim, i: usize, t: usize, ammo: u32, wpn: Weapon) {
        let t_hp = sim.combat_hp(t);
        sim.combat.weapons[i] = wpn;
        {
            let c = &mut sim.agents[i].combat;
            c.alive = true;
            c.target = Some(t as u32);
            c.ammo = ammo;
            c.last_shot_tick = 0;
            c.timed_action = NO_ACTION;
            c.los_candidate = None;
        }
        let brain = sim.brains.brain_mut(i).expect("brain");
        brain.ws.set_fact(npc::F_ALERT);
        brain.ws.set_fact(npc::F_IN_COMBAT);
        brain.ws.set_num(npc::N_AMMO, ammo as f32);
        brain.ws.set_num(npc::N_ENEMY_HP, t_hp);
        brain.apply_plan(npc::GOAL_COMBAT, TEST_FIRE_PLAN.to_vec());
    }

    #[test]
    fn healing_and_panicking_allies_hear_fire_without_taking_a_squad_target() {
        if !combat_assets_available() {
            return;
        }
        for threads in [1, 4] {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
            pool.install(|| {
                let mut sim = combat_test_world(CROWD_MIN + 1);
                // Keep the eligible set sparse. Only these five slots have
                // positions in range of the volley.
                for i in 8..sim.agents.len() {
                    sim.agents[i].combat.target = Some(1 - (i as u32 & 1));
                }
                place_pair(&mut sim, 0, 1, 0.);
                for i in [3, 5, 7] {
                    place_agent(&mut sim, i, 10., TEST_Y, i as f32);
                    sim.agents[i].combat.target = None;
                }
                sim.combat_set_hp(3, 20.);
                let brain = sim.brains.brain_mut(3).unwrap();
                brain.ws.set_fact(npc::F_LOW_HP);
                brain.ws.set_num(npc::N_HP, 20.);
                brain.apply_plan(npc::GOAL_HEAL, vec![npc::ACT_HEAL]);
                let healer = &mut sim.agents[3].combat;
                healer.timed_action = npc::ACT_HEAL;
                healer.last_damaged_tick = 119;
                sim.agents[5].combat.panic = true;
                sim.agents[5].combat.panic_until_tick = 150;
                arm_fire_step(&mut sim, 0, 1, 30, test_weapon(45., 1., 1., 1));
                begin_combat_tick(&mut sim, 120);
                let mut counters = TickCounters::default();
                sim.combat_fire(120, &mut counters);
                assert_eq!(counters.shots, 1);
                assert_eq!(sim.combat_hp(3), 20.);
                for i in [3, 5] {
                    assert_eq!(sim.agents[i].combat.target, None);
                    assert_eq!(sim.agents[i].combat.los_candidate, Some(0));
                }
                assert_eq!(sim.agents[7].combat.target, Some(0));
            });
        }
    }

    #[test]
    fn ready_shooters_read_target_hp_in_slot_order_across_healing() {
        if !combat_assets_available() {
            return;
        }
        let run = |threads| {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
            pool.install(|| {
                let mut sim = combat_test_world(CROWD_MIN + 1);
                let target = 1;
                sim.combat_set_hp(target, 20.);
                let brain = sim.brains.brain_mut(target).unwrap();
                brain.ws.set_fact(npc::F_LOW_HP);
                brain.ws.set_num(npc::N_HP, 20.);
                brain.apply_plan(npc::GOAL_HEAL, vec![npc::ACT_HEAL]);
                let shooters = [0, CROWD_MIN];
                for i in shooters {
                    place_pair(&mut sim, i, target, 0.);
                    arm_fire_step(&mut sim, i, target, 30, test_weapon(45., 1., 1., 1));
                    sim.agents[i].combat.timed_action = npc::ACT_FIRE;
                }
                // No confirmation rays. Inspect the pre-action facts
                // without the confirmation pass refreshing either shooter.
                for tick in 120..=121 {
                    let before = sim.combat_hp(target);
                    begin_combat_tick(&mut sim, tick);
                    sim.combat.los_budget = 0;
                    sim.combat_fire(tick, &mut TickCounters::default());
                    let after = sim.combat_hp(target);
                    assert!(after > before);
                    let hp = shooters.map(|i| sim.brains.brain(i).unwrap().ws.num(npc::N_ENEMY_HP));
                    assert_eq!(hp, [before, after]);
                    assert_eq!(sim.combat.fire_reqs.len(), 2);
                }
            });
        };
        run(1);
        run(4);
    }

    #[test]
    fn fire_queue_orders_chunks_by_ready_tick_then_slot() {
        if !combat_assets_available() {
            return;
        }
        let run = |threads| {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            pool.install(|| {
                let mut sim = combat_test_world(CROWD_MIN + 2);
                // The last partial chunk has the oldest request. Two other
                // chunks tie, and one action starts while still on cooldown.
                let shooters = [0, CROWD_CHUNK - 2, CROWD_CHUNK, CROWD_MIN];
                for (j, (&i, delay)) in shooters.iter().zip([5, 99, 5, 3]).enumerate() {
                    place_pair(&mut sim, i, i + 1, 200. * j as f32);
                    arm_fire_step(&mut sim, i, i + 1, 30, test_weapon(45., 1., 1., delay));
                }
                let mut history = Vec::new();
                for tick in 10..=12 {
                    begin_combat_tick(&mut sim, tick);
                    sim.combat.los_budget = 1;
                    let mut counts = TickCounters::default();
                    sim.combat_fire(tick, &mut counts);
                    assert_eq!(counts.shots, 1);
                    let waiting = &sim.agents[CROWD_CHUNK - 2].combat;
                    assert_eq!(
                        (waiting.timed_action, waiting.action_start_tick),
                        (npc::ACT_FIRE, 10)
                    );
                    history.push(shooters.map(|i| sim.agent_ammo(i)));
                }
                history
            })
        };
        let single = run(1);
        assert_eq!(
            single,
            [[30, 30, 30, 29], [29, 30, 30, 29], [29, 30, 29, 29]]
        );
        assert_eq!(run(4), single);
    }

    fn place_pair(sim: &mut WorldSim, a: usize, b: usize, z: f32) {
        place_agent(sim, a, 0.0, TEST_Y, z);
        place_agent(sim, b, 10.0, TEST_Y, z);
    }

    /// C1: last cartridge with a miss. The shot is confirmed on the fired
    /// step without a false `PreconditionFailed`; the empty magazine fails the
    /// *next* step legitimately.
    #[test]
    fn c1_last_cartridge_miss_confirms_without_false_replan() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(2);
        place_pair(&mut sim, 0, 1, 0.0);
        arm_fire_step(&mut sim, 0, 1, 1, test_weapon(45.0, 10.0, 0.0, 1));

        begin_combat_tick(&mut sim, 1);
        let mut c = TickCounters::default();
        sim.combat_fire(1, &mut c);
        assert_eq!(c.shots, 1, "one shot attempted");
        assert_eq!(c.hits, 0, "forced miss");
        assert_eq!(sim.agent_ammo(0), 0, "last round consumed");
        assert_eq!(c.replans, 0, "no false replan on the performed shot");
        assert_eq!(sim.combat.replan_precondition, 0);
        {
            let brain = sim.brains.brain(0).unwrap();
            assert!(!brain.dirty, "cursor confirmed, brain stays clean");
            assert_eq!(brain.current_action(), Some(npc::ACT_FIRE));
            assert_eq!(
                brain.ws.num(npc::N_ENEMY_HP),
                100.0,
                "nominal FIRE_DAMAGE must not overwrite the real miss"
            );
        }
        // Next tick: the empty magazine genuinely fails the next fire step.
        begin_combat_tick(&mut sim, 2);
        let mut c2 = TickCounters::default();
        sim.combat_fire(2, &mut c2);
        assert_eq!(c2.shots, 0);
        assert_eq!(c2.replans, 1, "empty magazine triggers a legitimate replan");
        assert_eq!(sim.combat.replan_precondition, 1);
        assert!(sim.brains.brain(0).unwrap().dirty);
    }

    /// C1: last cartridge kills the target — confirmed without a false failure
    /// and without duplicated damage.
    #[test]
    fn c1_last_cartridge_kill_confirms_without_false_replan() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(2);
        place_pair(&mut sim, 0, 1, 0.0);
        sim.combat_set_hp(1, 10.0);
        arm_fire_step(&mut sim, 0, 1, 1, test_weapon(45.0, 10.0, 1.0, 1));

        begin_combat_tick(&mut sim, 1);
        let mut c = TickCounters::default();
        sim.combat_fire(1, &mut c);
        assert_eq!(c.shots, 1);
        assert_eq!(c.hits, 1);
        assert_eq!(c.deaths, 1, "target killed");
        assert_eq!(c.damage_total, 10.0, "damage applied exactly once");
        assert_eq!(c.replans, 0, "no false precondition failure on the kill");
        assert_eq!(sim.combat.replan_precondition, 0);
        assert_eq!(sim.agent_ammo(0), 0);
        assert_eq!(sim.agent_hp(1), 0.0);
        assert!(sim.agent_combat_target(0).is_none(), "contact dropped after death");
    }

    /// C1: kill with a full magazine — previously the post-shot
    /// `enemy_hp == 0` broke `enemy_hp > 0` and caused a false replan.
    #[test]
    fn c1_full_magazine_kill_has_no_false_precondition_failure() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(2);
        place_pair(&mut sim, 0, 1, 0.0);
        sim.combat_set_hp(1, 10.0);
        arm_fire_step(&mut sim, 0, 1, 30, test_weapon(45.0, 10.0, 1.0, 1));

        begin_combat_tick(&mut sim, 1);
        let mut c = TickCounters::default();
        sim.combat_fire(1, &mut c);
        assert_eq!(c.shots, 1);
        assert_eq!(c.hits, 1);
        assert_eq!(c.deaths, 1);
        assert_eq!(sim.agent_ammo(0), 29, "one round spent");
        assert_eq!(c.damage_total, 10.0);
        assert_eq!(c.replans, 0, "no false precondition failure on the kill");
        assert_eq!(sim.combat.replan_precondition, 0);
        assert!(!sim.agent_alive(1));
    }

    /// C1: reload 0 -> 30 — previously the WS was refilled before the
    /// `ammo < 30` check, so every completed reload replanned falsely.
    #[test]
    fn c1_reload_zero_to_thirty_confirms_without_false_replan() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(2);
        place_pair(&mut sim, 0, 1, 0.0);
        sim.combat_set_hp(1, 50.0);
        sim.combat.weapons[0] = test_weapon(45.0, 10.0, 0.0, 1);
        {
            let c = &mut sim.agents[0].combat;
            c.target = Some(1);
            c.ammo = 0;
            c.last_shot_tick = 0;
            c.timed_action = NO_ACTION;
        }
        {
            let brain = sim.brains.brain_mut(0).unwrap();
            brain.ws.set_fact(npc::F_ALERT);
            brain.ws.set_fact(npc::F_IN_COMBAT);
            brain.ws.set_num(npc::N_AMMO, 0.0);
            brain.ws.set_num(npc::N_ENEMY_HP, 50.0);
            brain.apply_plan(
                npc::GOAL_COMBAT,
                vec![
                    npc::ACT_RELOAD,
                    npc::ACT_FIRE,
                    npc::ACT_FIRE,
                    npc::ACT_FINISH_COMBAT,
                ],
            );
        }

        // Reload takes 2 s = 120 ticks at 60 Hz after the action start tick.
        assert_eq!(sim.agent_reload_window(0), None);
        let mut total_replans = 0u64;
        let mut total_shots = 0u64;
        for tick in 1..=121u64 {
            begin_combat_tick(&mut sim, tick);
            let mut c = TickCounters::default();
            sim.combat_fire(tick, &mut c);
            sim.tick += 1;
            assert_eq!(sim.agent_reload_window(0), (tick < 121).then_some((2, 122)));
            total_replans += c.replans;
            total_shots += c.shots;
        }
        assert_eq!(sim.agent_ammo(0), 30, "magazine refilled to 30");
        assert_eq!(total_replans, 0, "completed reload must not replan");
        assert_eq!(sim.combat.replan_precondition, 0);
        assert_eq!(total_shots, 0, "no shot before the reload completes");
        let brain = sim.brains.brain(0).unwrap();
        assert!(!brain.dirty);
        assert_eq!(brain.current_action(), Some(npc::ACT_FIRE));
        assert_eq!(brain.ws.num(npc::N_AMMO), 30.0);
    }

    /// C1: the target dies by another shooter earlier in the same tick — the
    /// second shooter must not fire, not damage and not report a false
    /// precondition failure; every damage unit has a single author.
    #[test]
    fn c1_target_killed_by_another_shooter_takes_no_second_shot() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(3);
        place_agent(&mut sim, 0, 0.0, TEST_Y, 0.0);
        place_agent(&mut sim, 2, 0.0, TEST_Y, 5.0);
        place_agent(&mut sim, 1, 10.0, TEST_Y, 0.0);
        arm_fire_step(&mut sim, 0, 1, 30, test_weapon(45.0, 100.0, 1.0, 1));
        arm_fire_step(&mut sim, 2, 1, 30, test_weapon(45.0, 100.0, 1.0, 1));

        begin_combat_tick(&mut sim, 1);
        let mut c = TickCounters::default();
        sim.combat_fire(1, &mut c);
        assert_eq!(c.shots, 1, "only the first shooter fires");
        assert_eq!(c.hits, 1);
        assert_eq!(c.deaths, 1);
        assert_eq!(c.damage_total, 100.0, "no second damage application");
        assert_eq!(c.replans, 0, "target loss is a contact drop, not a precondition failure");
        assert_eq!(sim.combat.replan_precondition, 0);
        assert_eq!(sim.agent_ammo(0), 29);
        assert_eq!(sim.agent_ammo(2), 30, "second shooter kept its round");
        assert!(sim.agent_combat_target(2).is_none());
        assert!(sim.brains.brain(2).unwrap().dirty);
    }

    /// C2: a closed queue of K ready shooters with the fire reserve B gets
    /// every eligible request checked within `ceil(K / B)` ticks while the
    /// target-search stream is saturating its own quota behind a wall.
    #[test]
    fn c2_closed_fire_queue_serves_k_in_ceil_k_over_b_ticks() {
        if !combat_assets_available() {
            return;
        }
        // 64 shooters (even IDs 0..126) + their enemies + 32 blocked pairs.
        let mut sim = combat_test_world(192);
        for k in 0..64usize {
            let z = 200.0 * k as f32;
            place_agent(&mut sim, 2 * k, 0.0, TEST_Y, z);
            place_agent(&mut sim, 2 * k + 1, 10.0, TEST_Y, z);
            arm_fire_step(&mut sim, 2 * k, 2 * k + 1, 30, test_weapon(45.0, 1.0, 1.0, 1));
        }
        // Blocked search stream: 32 pairs behind a wall at x = 510.
        sim.physics
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(0.5, 20.0, 60.0))
                    .at(Vec3::new(510.0, TEST_Y, 20031.0)),
            )
            .expect("wall body");
        sim.physics.step(1.0 / 60.0);
        for k in 0..32usize {
            let even = 128 + 2 * k;
            let odd = 129 + 2 * k;
            let z = 20000.0 + k as f32;
            place_agent(&mut sim, even, 500.0, TEST_Y, z);
            place_agent(&mut sim, odd, 520.0, TEST_Y, z);
        }
        let mut total_shots = 0u64;
        for tick in 1..=2u64 {
            // Keep the target-search queue saturated every tick.
            for k in 0..32usize {
                let even = 128 + 2 * k;
                let c = &mut sim.agents[even].combat;
                c.los_candidate = Some((129 + 2 * k) as u32);
                c.candidate_since_tick = 0;
            }
            let mut c = TickCounters::default();
            sim.combat_sensors(tick, &mut c);
            sim.combat_fire(tick, &mut c);
            total_shots += c.shots;
            if tick == 1 {
                assert_eq!(c.shots, 32, "fire reserve B = 32 shots in tick 1");
            } else {
                assert_eq!(c.shots, 32, "remaining 32 shots in tick 2");
            }
        }
        assert_eq!(total_shots, 64, "ceil(K/B) = ceil(64/32) = 2 ticks");
        for k in 0..64usize {
            assert_eq!(
                sim.agent_ammo(2 * k),
                29,
                "shooter {} fired exactly once",
                2 * k
            );
        }
        assert_eq!(sim.combat.los_granted_acquire, 64, "search quota spent each tick");
        assert!(
            sim.combat.los_rejected_acquire > 0,
            "search queue overloaded: {} rejected",
            sim.combat.los_rejected_acquire
        );
        assert_eq!(sim.combat.los_granted_fire, 64);
        assert_eq!(sim.combat.los_rejected_fire, 64, "32 waiting shots per tick");
        assert_eq!(sim.combat.fire_ready_wait_max, 1, "second half waited one tick");
        assert_eq!(sim.combat.fire_ready_wait_sum, 32);
    }

    /// C2: without any capture demand, fire may take the whole free remainder
    /// of the tick instead of only its 32-ray reserve.
    #[test]
    fn c2_fire_takes_the_whole_remainder_without_capture() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(128);
        for k in 0..64usize {
            let z = 200.0 * k as f32;
            place_agent(&mut sim, 2 * k, 0.0, TEST_Y, z);
            place_agent(&mut sim, 2 * k + 1, 10.0, TEST_Y, z);
            arm_fire_step(&mut sim, 2 * k, 2 * k + 1, 30, test_weapon(45.0, 1.0, 1.0, 1));
        }
        // Tick 10: slot 0 only has even shooters (with targets); no agent
        // searches for a candidate, so the sensor phase spends zero rays.
        let mut c = TickCounters::default();
        sim.combat_sensors(10, &mut c);
        assert_eq!(sim.combat.los_granted_acquire, 0, "no capture demand");
        sim.combat_fire(10, &mut c);
        assert_eq!(c.shots, 64, "all 64 ready shots in one tick");
        assert_eq!(sim.combat.los_granted_fire, 64);
        assert_eq!(sim.combat.los_rejected_fire, 0);
        assert_eq!(sim.combat.fire_ready_wait_max, 9, "ready at tick 1, fired at 10");
    }

    /// C2: a stream of new candidates behind a wall cannot starve a pair of
    /// high-ID agents that see each other.
    #[test]
    fn c2_blocked_candidate_stream_does_not_starve_visible_high_id_pair() {
        if !combat_assets_available() {
            return;
        }
        // IDs 0..95: 48 pairs behind a wall; IDs 126/127: visible high pair.
        let mut sim = combat_test_world(128);
        sim.physics
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(0.5, 20.0, 40.0))
                    .at(Vec3::new(510.0, TEST_Y, 20024.0)),
            )
            .expect("wall body");
        sim.physics.step(1.0 / 60.0);
        for k in 0..48usize {
            let z = 20000.0 + k as f32;
            place_agent(&mut sim, 2 * k, 500.0, TEST_Y, z);
            place_agent(&mut sim, 2 * k + 1, 520.0, TEST_Y, z);
        }
        place_agent(&mut sim, 126, 0.0, TEST_Y, 0.0);
        place_agent(&mut sim, 127, 10.0, TEST_Y, 0.0);
        arm_fire_step(&mut sim, 126, 127, 30, test_weapon(45.0, 1.0, 1.0, 1));
        arm_fire_step(&mut sim, 127, 126, 30, test_weapon(45.0, 1.0, 1.0, 1));

        // Tick 1: the search phase saturates its quota on blocked candidates.
        for k in 0..32usize {
            let even = 2 * k;
            let c = &mut sim.agents[even].combat;
            c.los_candidate = Some((2 * k + 1) as u32);
            c.candidate_since_tick = 0;
        }
        let mut c = TickCounters::default();
        sim.combat_sensors(1, &mut c);
        assert_eq!(
            sim.combat.los_granted_acquire, 32,
            "search quota is fully spent on blocked candidates"
        );
        sim.combat_fire(1, &mut c);
        assert_eq!(c.shots, 2, "the visible high-ID pair fires in the same tick");
        assert_eq!(sim.agent_ammo(126), 29);
        assert_eq!(sim.agent_ammo(127), 29);
        assert_eq!(sim.combat.los_granted_fire, 2);
        assert!(
            sim.combat.los_rejected_acquire > 0,
            "stream overloaded the search queue: {} rejected",
            sim.combat.los_rejected_acquire
        );
    }

    #[test]
    fn zero_fire_quotas_account_for_the_entire_queue_without_shooting() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(2);
        place_agent(&mut sim, 0, 0., TEST_Y, 0.);
        place_agent(&mut sim, 1, 10., TEST_Y, 0.);
        arm_fire_step(&mut sim, 0, 1, 30, test_weapon(45., 1., 1., 1));
        for (tick, allowance, limit) in [(1, 0, 1), (2, 0, 0), (3, 1, 0)] {
            begin_combat_tick(&mut sim, tick);
            sim.combat.los_budget = allowance;
            sim.combat.fire_detail_limit = limit;
            sim.combat_fire(tick, &mut TickCounters::default());
            assert_eq!(sim.combat.los_requests_fire, tick);
            assert_eq!(sim.combat.los_rejected_fire, tick);
            assert_eq!(sim.combat.fire_detail_deferred, tick - 1);
            assert_eq!(sim.combat.los_granted_fire, 0);
            assert_eq!(sim.agent_ammo(0), 30);
        }
    }

    /// C2: under overload the detailed-combat limit bounds ready shots per
    /// tick; the oldest ready shot is served first, so every shooter fires
    /// once within `ceil(K / limit)` ticks.
    #[test]
    fn c2_detail_limit_serves_ready_shots_by_age_without_starvation() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(128);
        for k in 0..64usize {
            let z = 200.0 * k as f32;
            place_agent(&mut sim, 2 * k, 0.0, TEST_Y, z);
            place_agent(&mut sim, 2 * k + 1, 10.0, TEST_Y, z);
            arm_fire_step(&mut sim, 2 * k, 2 * k + 1, 30, test_weapon(45.0, 1.0, 1.0, 1));
        }
        sim.combat.fire_detail_limit = 8;
        let mut total_shots = 0u64;
        let mut wait_max_seen = 0u64;
        for tick in 1..=8u64 {
            begin_combat_tick(&mut sim, tick);
            let mut c = TickCounters::default();
            sim.combat_fire(tick, &mut c);
            total_shots += c.shots;
            wait_max_seen = wait_max_seen.max(sim.combat.fire_ready_wait_max);
        }
        assert_eq!(total_shots, 64, "every ready shot served within ceil(64/8) ticks");
        assert_eq!(wait_max_seen, 7, "oldest waiting shot served last");
        assert_eq!(sim.combat.fire_detail_deferred, 56 * 8);
        for k in 0..64usize {
            assert_eq!(
                sim.agent_ammo(2 * k),
                29,
                "shooter {} fired exactly once",
                2 * k
            );
        }
    }

    // ---- plan 67 W2: restored combat age priority ---------------------------

    /// Plan 67 W2: the target-search queue (quota 32) grants exactly 31/32/33
    /// requests with 31/32/33 candidates; ages are ordered ascending and a
    /// tie is broken by agent index, so an older request of a greater ID is
    /// served before a younger one of a lower ID.
    #[test]
    fn plan67_w2_candidate_quota_31_32_33_and_older_high_id() {
        if !combat_assets_available() {
            return;
        }
        let n = 68usize;
        let mut sim = combat_test_world(n);
        for i in 0..n {
            place_agent(
                &mut sim,
                i,
                1000.0 + (i % 8) as f32 * 2.0,
                TEST_Y,
                20000.0 + (i / 8) as f32 * 2.0,
            );
        }
        for k in 0..33usize {
            let even = 2 * k;
            sim.agents[even].combat = AgentCombat::new(even);
            sim.agents[even].combat.target = Some((even + 1) as u32);
        }
        for k in 31..=33usize {
            for i in 0..n {
                sim.agents[i].combat = AgentCombat::new(i);
                sim.agents[i].combat.target = Some((i ^ 1) as u32);
            }
            for j in 0..k {
                let even = 2 * j;
                let c = &mut sim.agents[even].combat;
                c.los_candidate = Some((even + 1) as u32);
                // Lower index = younger request; the greatest ID is the oldest.
                c.candidate_since_tick = 1000 - j as u64;
            }
            sim.combat.alive_counts = [(n / 2) as u32, (n / 2) as u32];
            sim.combat.los_granted_acquire = 0;
            sim.combat.los_rejected_acquire = 0;
            sim.combat.los_requests_acquire = 0;
            begin_combat_tick(&mut sim, 5);
            let mut c = TickCounters::default();
            sim.combat_sensors(5, &mut c);
            let expected_granted = k.min(COMBAT_LOS_ACQUIRE_QUOTA);
            let expected_rejected = k - expected_granted;
            assert_eq!(
                sim.combat.los_granted_acquire as usize, expected_granted,
                "k={k}: granted search rays"
            );
            assert_eq!(
                sim.combat.los_rejected_acquire as usize, expected_rejected,
                "k={k}: rejected search requests"
            );
            let deferred: Vec<usize> = (0..k)
                .map(|j| 2 * j)
                .filter(|&i| sim.agents[i].combat.los_candidate.is_some())
                .collect();
            assert_eq!(
                deferred.len(),
                expected_rejected,
                "k={k}: pending candidates left after the quota"
            );
            if k == 33 {
                // Agent 64 (highest ID) carries the oldest request (age 968)
                // and is served; agent 0 (lowest ID) is the youngest (1000)
                // and stays pending with its original age.
                assert_eq!(sim.agents[64].combat.candidate_since_tick, 968);
                assert!(
                    sim.agents[64].combat.los_candidate.is_none(),
                    "the older request of the greater ID must be served first"
                );
                assert_eq!(
                    sim.agents[0].combat.los_candidate,
                    Some(1),
                    "the younger request of the lower ID is deferred"
                );
                assert_eq!(
                    sim.agents[0].combat.candidate_since_tick, 1000,
                    "a deferred candidate keeps its age"
                );
                assert_eq!(deferred, vec![0], "only the youngest request waits");
            } else {
                assert!(deferred.is_empty(), "k={k}: every request fits the quota");
            }
        }
    }

    /// Plan 67 W2: the stale-contact queue (quota 512) validates exactly
    /// 511/512/513 contacts for 511/512/513 requests, oldest validation first,
    /// so an older request of a greater ID wins over a younger lower ID.
    #[test]
    fn plan67_w2_stale_quota_511_512_513_and_older_high_id() {
        if !combat_assets_available() {
            return;
        }
        let n = 1026usize;
        let mut sim = combat_test_world(n);
        for i in 0..n {
            place_agent(
                &mut sim,
                i,
                1000.0 + (i % 100) as f32 * 0.1,
                TEST_Y,
                20000.0 + (i / 100) as f32 * 0.1,
            );
            sim.agents[i].combat = AgentCombat::new(i);
        }
        for k in 0..513usize {
            sim.agents[2 * k].combat.target = Some(1);
        }
        begin_combat_tick(&mut sim, 6000);
        for k in 511..=513usize {
            for j in 0..513 {
                sim.agents[2 * j].combat.contact_checked_tick = 0;
            }
            sim.combat.stale_checked = 0;
            sim.combat.stale_deferred = 0;
            // Lower index = younger validation; the greatest ID is the oldest.
            let mut stale: Vec<(u64, u32)> = (0..k)
                .map(|j| (5000 - j as u64, (2 * j) as u32))
                .collect();
            let mut c = TickCounters::default();
            sim.combat_process_stale_queue(6000, &mut stale, &mut c);
            let expected_checked = k.min(COMBAT_STALE_CHECK_QUOTA);
            let expected_deferred = k - expected_checked;
            assert_eq!(
                sim.combat.stale_checked as usize, expected_checked,
                "k={k}: stale validations performed"
            );
            assert_eq!(
                sim.combat.stale_deferred as usize, expected_deferred,
                "k={k}: stale validations deferred"
            );
            let checked: Vec<usize> = (0..k)
                .map(|j| 2 * j)
                .filter(|&i| sim.agents[i].combat.contact_checked_tick == 6000)
                .collect();
            assert_eq!(checked.len(), expected_checked, "k={k}: checked contacts");
            if k == 513 {
                // Agent 1024 (highest ID, oldest validation 4488) and agent 2
                // (older validation 4999 than agent 0's 5000) are checked;
                // agent 0 (lowest ID, youngest) is deferred.
                assert!(checked.contains(&1024), "the oldest high-ID contact is checked");
                assert!(checked.contains(&2), "an older request at a greater ID wins");
                assert_eq!(
                    sim.agents[0].combat.contact_checked_tick, 0,
                    "the youngest low-ID contact is deferred"
                );
                assert!(!checked.contains(&0));
            } else {
                assert_eq!(expected_deferred, 0, "k={k}: all contacts fit the quota");
            }
        }
    }

    /// Seeds up to 40 blocked candidate requests for the pairs behind the
    /// wall: only agents without a candidate or target get a request, so a
    /// pending candidate keeps its original age across ticks.
    fn plan67_seed_candidates(sim: &mut WorldSim, tick: u64, pairs: usize) {
        let mut created = 0usize;
        for k in 0..pairs {
            let even = 2 * k;
            if created >= 40 {
                break;
            }
            if sim.agents[even].combat.los_candidate.is_none()
                && sim.agents[even].combat.target.is_none()
            {
                let c = &mut sim.agents[even].combat;
                c.los_candidate = Some((even + 1) as u32);
                // Stagger the request ages a little so a saturated queue
                // orders by age, not only by the tick of creation.
                c.candidate_since_tick = tick.saturating_sub((created % 4) as u64);
                created += 1;
            }
        }
    }

    /// Plan 67 W2: with the candidate queue over its 32-ray quota, a restored
    /// world serves the same candidates in the same order as the continuous
    /// run. Before the fix the restored age marks were all reset to the
    /// snapshot tick, which reordered the queue by index.
    #[test]
    fn plan67_w2_restored_combat_quotas_match_continuous_run() {
        if !combat_assets_available() {
            return;
        }
        let config = SimConfig {
            root: TEST_ROOT.to_owned(),
            level: "labx8".to_owned(),
            agents: 96,
            hz: 60,
            plan_budget: 0,
            plan_budget_us: 0,
            nav_budget: 0,
            nav_budget_us: 0,
            no_nav: true,
            combat: true,
            allow_overlap_spawn: true,
            ..SimConfig::default()
        };
        let mut a = WorldSim::new(&config).expect("combat world must build");
        a.physics
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(0.5, 20.0, 60.0))
                    .at(Vec3::new(510.0, TEST_Y, 20024.0)),
            )
            .expect("wall body");
        a.physics.step(1.0 / 60.0);
        for k in 0..48usize {
            let z = 20000.0 + k as f32;
            place_agent(&mut a, 2 * k, 500.0, TEST_Y, z);
            place_agent(&mut a, 2 * k + 1, 520.0, TEST_Y, z);
        }
        // Save the saturated queue before the first volley can kill or
        // alert its members. Previously this relied on a 36-tick cold gun.
        const SAVE_TICK: u64 = 5;
        for tick in 0..SAVE_TICK {
            plan67_seed_candidates(&mut a, tick, 48);
            a.tick();
        }
        // A quota of 32 can consume all three older cohorts out of 40.
        // Set distinct ages on the actual pending queue at the save boundary.
        for (rank, c) in a
            .agents
            .iter_mut()
            .step_by(2)
            .map(|agent| &mut agent.combat)
            .filter(|c| c.los_candidate.is_some())
            .enumerate()
        {
            c.candidate_since_tick = SAVE_TICK - 1 - (rank % 4) as u64;
        }
        let pending: Vec<(usize, u64)> = (0..48)
            .map(|k| 2 * k)
            .filter(|&i| a.agents[i].combat.los_candidate.is_some())
            .map(|i| (i, a.agents[i].combat.candidate_since_tick))
            .collect();
        assert!(
            pending.len() >= 2,
            "the candidate queue must hold pending requests at save time: {pending:?}"
        );
        assert!(
            pending.iter().any(|&(_, t)| t != pending[0].1),
            "pending candidates must carry distinct ages: {pending:?}"
        );
        let bytes = a.save_snapshot().expect("combat snapshot must save");
        let mut b = WorldSim::from_snapshot(&config, &bytes).expect("combat snapshot must load");
        for i in 0..a.agents.len() {
            assert_eq!(
                a.agents[i].combat.candidate_since_tick,
                b.agents[i].combat.candidate_since_tick,
                "agent {i}: restored candidate age"
            );
            assert_eq!(
                a.agents[i].combat.contact_checked_tick,
                b.agents[i].combat.contact_checked_tick,
                "agent {i}: restored contact age"
            );
        }
        for tick in SAVE_TICK..70u64 {
            plan67_seed_candidates(&mut a, tick, 48);
            plan67_seed_candidates(&mut b, tick, 48);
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
                    "agent {i} axis {k} after the continuation"
                );
            }
        }
        for i in 0..a.agents.len() {
            let (ca, cb) = (&a.agents[i].combat, &b.agents[i].combat);
            assert_eq!(ca.alive, cb.alive, "agent {i} alive");
            assert_eq!(ca.target, cb.target, "agent {i} target");
            assert_eq!(ca.los_candidate, cb.los_candidate, "agent {i} candidate");
            assert_eq!(
                ca.candidate_since_tick, cb.candidate_since_tick,
                "agent {i} candidate age"
            );
            assert_eq!(
                ca.contact_checked_tick, cb.contact_checked_tick,
                "agent {i} contact age"
            );
            assert_eq!(ca.ammo, cb.ammo, "agent {i} ammo");
            assert_eq!(ca.last_shot_tick, cb.last_shot_tick, "agent {i} last shot");
            assert_eq!(
                a.agent_hp(i).to_bits(),
                b.agent_hp(i).to_bits(),
                "agent {i} hp"
            );
        }
        assert_eq!(a.counters.shots, b.counters.shots, "shots");
        assert_eq!(a.counters.hits, b.counters.hits, "hits");
        assert_eq!(a.counters.deaths, b.counters.deaths, "deaths");
        assert_eq!(
            a.counters.damage_total.to_bits(),
            b.counters.damage_total.to_bits(),
            "damage"
        );
    }

    /// Plan 73 E0 + plan 98 E1: a combat-tick shot is published as the same
    /// confirmed fact pair as the bullet paths — one `ShotEvent::ShotFired`
    /// (shooter eye position, direction to the target eye, deterministic FX
    /// seed and remaining magazine) followed by one `ShotEvent::BulletImpact`
    /// with a real bullet id — on the shared shot event stream, because ALife
    /// combat fires outside the ShotManager command queue.
    #[test]
    fn npc_projectile_spends_once_and_waits_for_contact() {
        if !combat_assets_available() {return;}
        let mut sim = combat_test_world(2);
        place_pair(&mut sim, 0, 1, 0.0);
        arm_fire_step(&mut sim, 0, 1, 3, test_weapon(45.0, 10.0, 1.0, 1));
        assert!(sim.set_shot_speed(1));
        sim.clear_shot_events();
        begin_combat_tick(&mut sim, 7);
        let hp=sim.combat_hp(1);
        let mut c = TickCounters::default();
        sim.combat_fire(7, &mut c);
        sim.shots_phase(7, &mut c);
        assert_eq!(sim.agents[0].combat.ammo,2);
        assert_eq!(sim.combat_hp(1),hp);
        assert!(matches!(sim.shot_events(),[ShotEvent::ShotFired{shooter:0,..}]));
        assert!(sim.shots().active());
        let bytes = sim.encode_shots_section().unwrap().unwrap();
        let saved = sim.decode_shots_section(Some(&bytes), 8).unwrap();
        sim.forget_shot_agent(0);
        assert!(!sim.shots().active());
        sim.shots = saved;
        for tick in 8..=3000 {
            sim.shots_phase(tick, &mut c);
            if !sim.shots().active() {break;}
        }
        assert!(!sim.shots().active());
        assert_eq!(sim.agents[0].combat.ammo, 2);
        assert_eq!(sim.shots().bullet_count(), 1);
        assert!(sim.encode_shots_section().is_ok());
    }

    #[test]
    fn combat_shot_is_published_as_shot_fired_and_bullet_impact_pair() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(2);
        place_pair(&mut sim, 0, 1, 0.0);
        arm_fire_step(&mut sim, 0, 1, 3, test_weapon(45.0, 10.0, 0.0, 1));
        sim.clear_shot_events();

        begin_combat_tick(&mut sim, 7);
        assert_eq!(sim.agent_last_shot_tick(0), None);
        let mut c = TickCounters::default();
        sim.combat_fire(7, &mut c);
        assert_eq!(c.shots, 1);

        let events = sim.shot_events().to_vec();
        assert_eq!(events.len(), 2, "one shot fact pair: {events:?}");
        let ShotEvent::ShotFired {
            tick,
            shooter,
            origin,
            direction,
            seed,
            ammo,
            ..
        } = events[0]
        else {
            panic!("first event must be ShotFired: {events:?}");
        };
        assert_eq!(tick, 7);
        assert_eq!(shooter, 0);
        assert_eq!(sim.agent_last_shot_tick(shooter as usize), Some(tick));
        // The combat path reports the remaining magazine, not a placeholder.
        assert_eq!(ammo, 2, "ammo after the third-to-last round");
        // Shooter 0 stands at (0, TEST_Y, 0); the shot starts at eye height.
        assert!(
            origin[0].abs() < 1e-4 && origin[2].abs() < 1e-4,
            "origin {origin:?}"
        );
        assert!(
            (origin[1] - (TEST_Y + COMBAT_EYE_HEIGHT)).abs() < 1e-4,
            "origin {origin:?}"
        );
        let len =
            (direction[0] * direction[0] + direction[1] * direction[1] + direction[2] * direction[2])
                .sqrt();
        assert!((len - 1.0).abs() < 1e-4, "unit direction {direction:?}");
        assert!(direction[0] > 0.9, "aims at the +X target: {direction:?}");
        let ShotEvent::BulletImpact {
            normal: None,
            surface: None,
            tick: itick,
            shooter: ishooter,
            bullet,
            kind,
            point,
            target,
        } = events[1]
        else {
            panic!("second event must be BulletImpact: {events:?}");
        };
        assert_eq!(itick, tick);
        assert_eq!(ishooter, shooter);
        assert_eq!(kind, BulletKind::Miss, "forced miss weapon");
        assert_eq!(target, None);
        let end_dist = ((point[0] - origin[0]).powi(2)
            + (point[1] - origin[1]).powi(2)
            + (point[2] - origin[2]).powi(2))
        .sqrt();
        assert!((end_dist - 45.0).abs() < 1e-3, "miss ends at range: {end_dist}");
        // The bullet id is a real record in the shared bullet pool.
        assert_eq!(sim.shots().bullet_count(), 1);
        let rec = sim.shots().latest_bullet().expect("bullet record");
        assert_eq!(rec.id, bullet);
        assert_eq!(rec.seed, seed);
        // Only events, the bullet pool and the id counter are touched.
        assert_eq!(sim.shots().stats.shots, 0);
        assert!(sim.shots().bullet_ids_exhausted() == false);
        // Draining hands the same pair over once and empties the queue.
        let mut drained = Vec::new();
        sim.drain_shot_events_into(&mut drained);
        assert_eq!(drained, events);
        assert!(sim.shot_events().is_empty());
        sim.drain_shot_events_into(&mut drained);
        assert_eq!(drained.len(), 2, "second drain must not duplicate facts");
        assert_eq!(sim.agent_last_shot_tick(0), Some(7));
        sim.apply_net_damage(0, 1000.0).unwrap();
        assert_eq!(sim.agent_last_shot_tick(0), None);
        assert!(sim.remove_agent(0));
        assert!(sim.respawn_agent(0, None));
        assert_eq!(sim.agent_last_shot_tick(0), None);
    }

    /// Plan 98 E1: a confirmed hit produces the hit kind and target, and the
    /// FX seed/ammo are deterministic across two identical runs.
    #[test]
    fn combat_hit_shot_pair_is_deterministic() {
        if !combat_assets_available() {
            return;
        }
        let run = || -> Vec<ShotEvent> {
            let mut sim = combat_test_world(2);
            place_pair(&mut sim, 0, 1, 0.0);
            arm_fire_step(&mut sim, 0, 1, 1, test_weapon(45.0, 10.0, 1.0, 1));
            sim.clear_shot_events();
            begin_combat_tick(&mut sim, 9);
            let mut c = TickCounters::default();
            sim.combat_fire(9, &mut c);
            assert_eq!(c.hits, 1);
            sim.shot_events().to_vec()
        };
        let a = run();
        let b = run();
        assert_eq!(a, b, "identical combat shots yield identical facts");
        assert_eq!(a.len(), 2, "ShotFired + BulletImpact: {a:?}");
        let ShotEvent::ShotFired { seed, ammo, .. } = a[0] else {
            panic!("first event must be ShotFired: {a:?}");
        };
        assert_eq!(ammo, 0, "last round of a one-round magazine");
        assert!(seed != 0, "deterministic FX seed is derived, not zero");
        let ShotEvent::BulletImpact { kind, target, .. } = a[1] else {
            panic!("second event must be BulletImpact: {a:?}");
        };
        assert_eq!(kind, BulletKind::ActorHit);
        assert_eq!(target, Some(1));
    }
    /// Plan 72/S1 + 70/B2: friendly fire is attributed but never targeted.
    /// `combat_on_damaged` writes the ally into `last_attacker`; the ally never
    /// becomes a `target` (neither through the damage reaction nor through the
    /// squad alert).
    #[test]
    fn plan72_s1_ally_hit_is_attributed_but_never_targeted() {
        if !combat_assets_available() {
            return;
        }
        // 0 (team 0), 1 (team 1), 2 (team 0): agent 0 hits its ally 2.
        let mut sim = combat_test_world(3);
        place_agent(&mut sim, 0, 0.0, TEST_Y, 0.0);
        place_agent(&mut sim, 1, 40.0, TEST_Y, 0.0);
        place_agent(&mut sim, 2, 10.0, TEST_Y, 0.0);
        let mut c = TickCounters::default();
        sim.combat_on_damaged(0, 2, 100.0, 88.0, 5, &mut c);
        assert_eq!(
            sim.agents[2].combat.last_attacker,
            Some(0),
            "an ally hit is attributed"
        );
        assert_eq!(sim.agents[2].combat.target, None, "an ally is never a target");
        assert_eq!(sim.agents[2].combat.last_damaged_tick, 5);
        assert_eq!(sim.agents[0].combat.target, None);
        assert_eq!(c.alerts, 0, "friendly fire alarms nobody");
        // The single gate refuses a direct acquisition of an ally as well.
        sim.combat_acquire(0, 2, 6, &mut c);
        assert_eq!(
            sim.agents[0].combat.target, None,
            "combat_acquire gates on the hostility predicate"
        );
        assert!(!sim.combat_hostile(0, 2));
        assert!(sim.combat_hostile(0, 1));

        // Squad alert (plan 72 S1): an ALife squad may mix combat teams. The
        // victim 0 (team 0, squad 9) is hit by 1 (team 1); agent 3 is in the
        // victim's squad and of the attacker's team, so the alarm must not
        // hand it its own ally as a target.
        let mut sim = combat_test_world(4);
        place_agent(&mut sim, 0, 0.0, TEST_Y, 0.0);
        place_agent(&mut sim, 1, 10.0, TEST_Y, 0.0);
        place_agent(&mut sim, 2, 30.0, TEST_Y, 0.0);
        place_agent(&mut sim, 3, 12.0, TEST_Y, 0.0);
        sim.agents[0].squad = Some(9);
        sim.agents[3].squad = Some(9);
        let mut c = TickCounters::default();
        sim.combat_on_damaged(1, 0, 100.0, 88.0, 5, &mut c);
        assert_eq!(sim.agents[0].combat.last_attacker, Some(1));
        assert_eq!(
            sim.agents[0].combat.target,
            Some(1),
            "the victim acquires its hostile attacker"
        );
        assert_eq!(
            sim.agents[3].combat.target, None,
            "an ally of the attacker gets no target from the squad alarm"
        );
        assert_eq!(c.alerts, 1, "only the victim acquires");
    }

    #[test]
    fn p115_squad_does_not_target_a_dead_attacker() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(4);
        place_agent(&mut sim, 0, 0.0, TEST_Y, 0.0);
        place_agent(&mut sim, 1, 10.0, TEST_Y, 0.0);
        place_agent(&mut sim, 2, 5.0, TEST_Y, 0.0);
        place_agent(&mut sim, 3, 12.0, TEST_Y, 0.0);
        sim.agents[0].squad = Some(9);
        sim.agents[2].squad = Some(9);
        let mut counters = TickCounters::default();
        sim.combat_kill(1, 0, &mut counters);
        begin_combat_tick(&mut sim, 5);
        sim.combat.alert_budget = COMBAT_ALERT_BUDGET;

        // A projectile already in flight can hit after its shooter dies.
        sim.combat_on_damaged(1, 0, 100.0, 88.0, 5, &mut counters);
        assert_eq!(sim.agents[0].combat.last_attacker, Some(1));
        assert_eq!(sim.agent_combat_target(0), None);
        assert_eq!(sim.agent_combat_target(2), None);
        assert_eq!(sim.combat.alert_budget, COMBAT_ALERT_BUDGET);
        assert_eq!(sim.combat.squad_alerts, 0);

        sim.combat_on_damaged(3, 0, 88.0, 76.0, 5, &mut counters);
        assert_eq!(sim.agent_combat_target(0), Some(3));
        assert_eq!(sim.agent_combat_target(2), Some(3));
        assert_eq!(sim.combat.squad_alerts, 1);
    }

    /// Plan 72/S1: the target search uses the single hostility predicate, not
    /// the agent index parity and not the nearest agent — a closer ally is
    /// skipped in favour of a hostile further away.
    #[test]
    fn plan72_s1_candidate_scan_skips_a_closer_ally() {
        if !combat_assets_available() {
            return;
        }
        // 0 and 2 are team 0 (allies); 1 is of the hostile team 1.
        let mut sim = combat_test_world(4);
        place_agent(&mut sim, 0, 0.0, TEST_Y, 0.0);
        place_agent(&mut sim, 2, 3.0, TEST_Y, 0.0);
        place_agent(&mut sim, 1, 25.0, TEST_Y, 0.0);
        place_agent(&mut sim, 3, 400.0, TEST_Y, 0.0);
        let mut c = TickCounters::default();
        // Tick 10: sensing stride slot 0 -> agent 0 looks around.
        sim.combat_sensors(10, &mut c);
        assert_eq!(
            sim.agents[0].combat.target,
            Some(1),
            "agent 0 picks the hostile 25 m away, not its ally at 3 m"
        );
        assert!(sim.combat_hostile(0, 1));
        assert!(!sim.combat_hostile(0, 2));
        // The fight develops over the next ticks: no agent ever targets an ally.
        for tick in 11..40u64 {
            sim.combat_sensors(tick, &mut c);
            for i in 0..sim.agents.len() {
                if let Some(t) = sim.agents[i].combat.target {
                    assert!(
                        sim.combat_hostile(i, t as usize),
                        "tick {tick}: agent {i} targets non-hostile agent {t}"
                    );
                }
            }
        }
        assert_eq!(
            sim.agents[2].combat.target,
            Some(1),
            "the ally acquires the same hostile, never agent 0"
        );
    }

    /// Plan 72/S1 + 70/B2: the per-agent attitude towards the player lives on
    /// the agent — default `Neutral`, reset on kill / removal / respawn, and
    /// the host hook `apply_player_hit` of the local weapon (plan 72B).
    #[test]
    fn plan72_s1_agent_attitude_is_per_agent_and_resets() {
        if !combat_assets_available() {
            return;
        }
        let mut sim = combat_test_world(3);
        for i in 0..3 {
            assert_eq!(sim.agent_attitude(i), Some(attitude::Attitude::Neutral));
            assert_eq!(
                sim.agent_attitude_score(i),
                Some(attitude::ATTITUDE_NEUTRAL_SCORE)
            );
            assert!(!sim.is_hostile_to_player(i));
        }
        assert!(!sim.player_in_combat());
        assert_eq!(sim.hostile_agents_to_player(), 0);
        assert_eq!(sim.agent_attitude(99), None);
        assert!(!sim.is_hostile_to_player(99));
        assert!(!sim.set_agent_attitude(99, attitude::Attitude::Friendly));
        assert!(sim.apply_player_hit(99, 15.0, 10.0, false).is_none());

        // A neutral NPC turns hostile from the first player hit.
        let out = sim.apply_player_hit(2, 15.0, 10.0, false).expect("live agent");
        assert_eq!(out.previous, attitude::Attitude::Neutral);
        assert_eq!(out.current, attitude::Attitude::Hostile);
        assert!(out.became_hostile);
        assert!(sim.is_hostile_to_player(2));
        assert_eq!(sim.hostile_agents_to_player(), 1);
        assert!(sim.player_in_combat());
        // The attitude is per agent: the others stay neutral.
        assert_eq!(sim.agent_attitude(0), Some(attitude::Attitude::Neutral));

        // A friendly NPC needs three 15-damage hits at 10 m.
        assert!(sim.set_agent_attitude(0, attitude::Attitude::Friendly));
        let first = sim.apply_player_hit(0, 15.0, 10.0, false).unwrap();
        assert_eq!(first.current, attitude::Attitude::Friendly);
        assert!(!first.became_hostile);
        let second = sim.apply_player_hit(0, 15.0, 10.0, false).unwrap();
        assert_eq!(second.current, attitude::Attitude::Neutral);
        assert!(!second.became_hostile);
        let third = sim.apply_player_hit(0, 15.0, 10.0, false).unwrap();
        assert_eq!(third.current, attitude::Attitude::Hostile);
        assert!(third.became_hostile);

        // Removal and respawn reset the attitude to Neutral.
        assert!(sim.remove_agent(0));
        assert_eq!(sim.agent_attitude(0), Some(attitude::Attitude::Neutral));
        assert!(sim.respawn_agent(0, None));
        assert_eq!(sim.agent_attitude(0), Some(attitude::Attitude::Neutral));
        // Death resets it too and a corpse takes no attitude hits.
        let mut c = TickCounters::default();
        sim.combat_kill(2, 1, &mut c);
        assert_eq!(sim.agent_attitude(2), Some(attitude::Attitude::Neutral));
        assert!(!sim.is_hostile_to_player(2));
        assert_eq!(sim.hostile_agents_to_player(), 0);
        assert!(!sim.player_in_combat());
        assert!(
            sim.apply_player_hit(2, 15.0, 0.0, false).is_none(),
            "a dead agent takes no attitude hits"
        );
    }

    /// Plan 72 S1 / 84 S1: the squad alarm at tick 60 never hands a squad
    /// mate its own team as a target (ALife squads mix the synthetic combat
    /// teams), a refused member does not spend the alert budget, and over the
    /// whole 60-tick run every snapshot writes and reloads while a tampered
    /// own-team target is refused at write time — the previous snapshot still
    /// loads.
    #[test]
    fn plan72_s1_squad_alert_at_tick_60_and_combat_write_gate() {
        if !combat_assets_available() {
            return;
        }
        // Phase 1: 60 ticks of the sensor phase; every tick writes a
        // snapshot the reader accepts (squad labels need an ALife binding, so
        // the squad scenario runs in its own world below).
        let config = combat_test_config(4);
        let mut sim = WorldSim::new(&config).expect("combat world must build");
        place_agent(&mut sim, 0, 0.0, TEST_Y, 0.0);
        place_agent(&mut sim, 1, 10.0, TEST_Y, 0.0);
        place_agent(&mut sim, 2, 300.0, TEST_Y, 0.0);
        place_agent(&mut sim, 3, 12.0, TEST_Y, 0.0);
        // This fixture saves immediately after sensing, without the normal
        // movement commit that reconciles the synthetic sensor positions.
        for i in 0..sim.agent_count() {
            let p = sim.agent_position(i).unwrap();
            sim.physics.set_character_position(sim.agents[i].character, Vec3::new(p.x, p.y, p.z))
                .expect("place the snapshot fixture's capsule");
        }
        let mut c = TickCounters::default();
        let mut valid_attempts = 0u32;
        for tick in 1..=60u64 {
            sim.tick = tick;
            sim.combat_sensors(tick, &mut c);
            for i in 0..sim.agents.len() {
                for (what, r) in [
                    ("target", sim.agents[i].combat.target),
                    ("LOS candidate", sim.agents[i].combat.los_candidate),
                ] {
                    if let Some(t) = r {
                        assert!(
                            sim.combat_hostile(i, t as usize),
                            "tick {tick}: agent {i} {what} is the non-hostile agent {t}"
                        );
                    }
                }
            }
            // Every tick of the run produces a snapshot the reader accepts.
            let bytes = sim
                .save_snapshot()
                .unwrap_or_else(|e| panic!("tick {tick}: combat snapshot must write: {e}"));
            WorldSim::from_snapshot(&config, &bytes)
                .unwrap_or_else(|e| panic!("tick {tick}: combat snapshot must load: {e}"));
            valid_attempts += 1;
        }
        assert_eq!(valid_attempts, 60, "60 valid write/load attempts");
        assert_eq!(
            sim.agents[3].combat.target,
            Some(0),
            "agent 3 (team 1) targets the hostile team 0, never its own team"
        );

        // Phase 2: the squad alarm at tick 60. Victim 0 (team 0, squad 9) is
        // hit by 1 (team 1); 3 is in the victim's squad but of the attacker's
        // team, so the alarm must not hand it its own ally (nor spend budget).
        let mut alert = WorldSim::new(&config).expect("combat world must build");
        place_agent(&mut alert, 0, 0.0, TEST_Y, 0.0);
        place_agent(&mut alert, 1, 10.0, TEST_Y, 0.0);
        place_agent(&mut alert, 2, 300.0, TEST_Y, 0.0);
        place_agent(&mut alert, 3, 12.0, TEST_Y, 0.0);
        alert.agents[0].squad = Some(9);
        alert.agents[3].squad = Some(9);
        let mut c = TickCounters::default();
        begin_combat_tick(&mut alert, 60);
        alert.combat.alert_budget = COMBAT_ALERT_BUDGET;
        alert.combat_on_damaged(1, 0, 100.0, 88.0, 60, &mut c);
        assert_eq!(
            alert.agents[0].combat.target,
            Some(1),
            "the victim acquires its hostile attacker"
        );
        assert_eq!(
            alert.agents[3].combat.target, None,
            "tick 60: an own-team squad mate gets no target from the alarm"
        );
        assert_eq!(alert.agents[3].combat.los_candidate, None);
        assert_eq!(alert.agents[3].combat.last_attacker, None);
        assert_eq!(
            alert.combat.alert_budget, COMBAT_ALERT_BUDGET,
            "a refused squad member does not spend the alert budget"
        );
        assert_eq!(c.alerts, 1, "only the victim acquires");
        assert_eq!(alert.combat.squad_alerts, 0);

        // Phase 3: the write gate. The valid snapshot taken above still loads
        // after the writer refuses a tampered own-team target.
        let previous = sim.save_snapshot().expect("valid snapshot before tampering");
        let saved = sim.agents[0].combat.target;
        sim.agents[0].combat.target = Some(2);
        let err = sim
            .save_snapshot()
            .expect_err("an own-team target must not reach a snapshot");
        assert!(err.contains("phase combat"), "{err}");
        assert!(err.contains("agent 0"), "{err}");
        assert!(err.contains("own team"), "{err}");
        sim.agents[0].combat.target = saved;
        // An own-team attacker (friendly fire) is a valid snapshot value.
        sim.agents[0].combat.last_attacker = Some(2);
        let ally_hit = sim
            .save_snapshot()
            .expect("an own-team last_attacker is valid");
        sim.agents[0].combat.last_attacker = None;
        let restored =
            WorldSim::from_snapshot(&config, &ally_hit).expect("ally attacker snapshot loads");
        assert_eq!(restored.agents[0].combat.last_attacker, Some(2));
        // The previous snapshot is untouched and still readable.
        let before = WorldSim::from_snapshot(&config, &previous).expect("previous snapshot loads");
        assert_eq!(before.agents[0].combat.target, saved);
    }
}
