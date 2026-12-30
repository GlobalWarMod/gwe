//! Data types of the Shot/Bullet Manager simulation core.

use super::*;

/// A collision-checked part of a bullet path on the current tick.
#[derive(Clone, Copy, Debug)]
pub struct FlightSegment {
    pub bullet: u64,
    pub tick: u64,
    pub from: [f32; 3],
    pub to: [f32; 3],
    pub source: Option<gwe_physics::CharacterId>,
    pub contact: Option<gwe_physics::CharacterId>,
    pub continues: bool,
}

/// Repair policy of a weapon (`repair_type` in GW item configs, e.g.
/// `repair_type = scope`; xray `CUIActorMenu::TryRepairItem` /
/// `RepairEffect_CurItem` / `allow_repair`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShotRepairType {
    /// Repair raises the condition up to `1.0` (xray `SetCondition(1.0)`; the
    /// default).
    Full,
    /// Repair raises the condition only up to `condition_repair_cap`
    /// (field/partial repair).
    Limited,
    /// Repair is forbidden (`repair_type = none` or `use_condition = false`;
    /// xray `allow_repair = false`).
    None,
}

impl ShotRepairType {
    /// Snapshot tag of the repair policy.
    pub(crate) fn to_u8(self) -> u8 {
        match self {
            Self::Full => 0,
            Self::Limited => 1,
            Self::None => 2,
        }
    }

    /// Parses a snapshot tag; `None` for an unknown value.
    pub(crate) fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Full),
            1 => Some(Self::Limited),
            2 => Some(Self::None),
            _ => None,
        }
    }
}

/// Stage of a reload (`EWeaponSubStates` in xray: `eSubstateReloadBegin`,
/// `eSubstateReloadInProcess`, `eSubstateReloadEnd`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShotReloadStage {
    /// Not reloading.
    None,
    /// Opening the weapon / starting the reload (`eSubstateReloadBegin`).
    Start,
    /// Reload in progress (`eSubstateReloadInProcess`): feeds one round per
    /// stage in tri-state mode; a single-stage reload (`tri_state_reload =
    /// false`) stays here for the whole duration.
    Mid,
    /// Closing the weapon / finishing the reload (`eSubstateReloadEnd`).
    End,
}

impl ShotReloadStage {
    /// Snapshot tag of the reload stage.
    pub(crate) fn to_u8(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Start => 1,
            Self::Mid => 2,
            Self::End => 3,
        }
    }

    /// Parses a snapshot tag; `None` for an unknown value.
    pub(crate) fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::None),
            1 => Some(Self::Start),
            2 => Some(Self::Mid),
            3 => Some(Self::End),
            _ => None,
        }
    }
}

/// Why a repair or condition change was refused (no state was modified).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShotRepairError {
    /// The shooter slot does not exist.
    UnknownShooter,
    /// Non-finite condition value.
    BadCondition,
    /// The weapon does not use condition (`use_condition = false`) or its
    /// `repair_type` forbids repair ([`ShotRepairType::None`]).
    NotRepairable,
    /// The condition is already at the repair ceiling (`repair` is a no-op,
    /// xray `TryRepairItem` returns at condition > 0.99).
    NothingToRepair,
}

/// Weapon parameters of one shooter (copied into [`Shooter`] on registration).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShotWeaponConfig {
    /// Magazine capacity (rounds).
    pub magazine_cap: u32,
    /// Initial reserve ammo (rounds).
    pub reserve_cap: u32,
    /// Damage applied by one hit.
    pub damage: f32,
    /// Maximum hitscan range (metres).
    pub range: f32,
    /// Minimum ticks between two shots.
    pub interval_ticks: u64,
    /// Ticks a reload takes.
    pub reload_ticks: u64,
    /// Base spread cone half-angle (degrees).
    pub spread_deg: f32,
    /// Recoil added per shot (degrees).
    pub recoil_step_deg: f32,
    /// Recoil cap (degrees).
    pub recoil_max_deg: f32,
    /// Condition lost per single shot (`condition_shot_dec` in GW/xray weapon
    /// ltx, e.g. `0.0008`; `0.0` = no wear, the default).
    pub condition_shot_dec: f32,
    /// Condition lost per follow-up shot of a burst/queue
    /// (`condition_queue_shot_dec` in xray; GW configs set it equal to
    /// `condition_shot_dec`). Stored for the future burst/auto mode: the
    /// current core fires single shots and always applies `condition_shot_dec`.
    pub condition_queue_shot_dec: f32,
    /// Spread growth per lost condition point
    /// (`fire_dispersion_condition_factor` in xray: `spread * (1 + factor *
    /// (1 - condition))`; `0.0` = off, the default).
    pub fire_dispersion_condition_factor: f32,
    /// Damage loss per lost condition point (GWE extension, no xray key:
    /// `damage * (1 - factor * (1 - condition))`; `0.0` = off, the default).
    pub damage_condition_factor: f32,
    /// Condition above which a misfire is impossible
    /// (`misfire_start_condition` in GW/xray, e.g. `0.7`; `0.0` = off).
    pub misfire_start_condition: f32,
    /// Misfire probability at `misfire_start_condition`
    /// (`misfire_start_prob`, e.g. `0.007`).
    pub misfire_start_prob: f32,
    /// Condition at which the misfire probability reaches `misfire_end_prob`
    /// (`misfire_end_condition`, e.g. `0.05`–`0.15`).
    pub misfire_end_condition: f32,
    /// Misfire probability at and below `misfire_end_condition`
    /// (`misfire_end_prob`, e.g. `0.11`).
    pub misfire_end_prob: f32,
    /// Whether wear, misfire and condition effects apply at all
    /// (`use_condition` in xray; default `true`). When `false` the weapon is
    /// always treated as condition `1.0`.
    pub use_condition: bool,
    /// Repair policy (`repair_type` in GW configs; default
    /// [`ShotRepairType::Full`]).
    pub repair_type: ShotRepairType,
    /// Highest condition a repair can reach with [`ShotRepairType::Limited`]
    /// (clamped `0..=1`; ignored by the other repair types; default `1.0`).
    pub condition_repair_cap: f32,
    /// Three-stage reload (`tri_state_reload` in GW/xray shotgun and launcher
    /// configs: `Start` → `Mid` per round → `End`). `false` (default) keeps the
    /// legacy single-timer reload of `reload_ticks`.
    pub tri_state_reload: bool,
    /// Ticks of the `Start` stage (open weapon) of a tri-state reload.
    pub reload_start_ticks: u64,
    /// Ticks of one `Mid` stage (one round inserted) of a tri-state reload.
    pub reload_mid_ticks: u64,
    /// Ticks of the `End` stage (close weapon) of a tri-state reload.
    pub reload_end_ticks: u64,
}

impl ShotWeaponConfig {
    /// Default weapon tuned for the tick rate `hz`.
    pub fn new(hz: u32) -> Self {
        let hz = hz.max(1) as f32;
        Self {
            magazine_cap: SHOT_MAGAZINE,
            reserve_cap: SHOT_RESERVE,
            damage: SHOT_DAMAGE,
            range: SHOT_RANGE,
            interval_ticks: ((SHOT_INTERVAL_SECS * hz).round() as u64).max(1),
            reload_ticks: ((SHOT_RELOAD_SECS * hz).round() as u64).max(1),
            spread_deg: SHOT_SPREAD_DEG,
            recoil_step_deg: SHOT_RECOIL_STEP_DEG,
            recoil_max_deg: SHOT_RECOIL_MAX_DEG,
            condition_shot_dec: 0.0,
            condition_queue_shot_dec: 0.0,
            fire_dispersion_condition_factor: 0.0,
            damage_condition_factor: 0.0,
            misfire_start_condition: 0.0,
            misfire_start_prob: 0.0,
            misfire_end_condition: 0.0,
            misfire_end_prob: 0.0,
            use_condition: true,
            repair_type: ShotRepairType::Full,
            condition_repair_cap: 1.0,
            tri_state_reload: false,
            reload_start_ticks: ((SHOT_RELOAD_START_SECS * hz).round() as u64).max(1),
            reload_mid_ticks: ((SHOT_RELOAD_MID_SECS * hz).round() as u64).max(1),
            reload_end_ticks: ((SHOT_RELOAD_END_SECS * hz).round() as u64).max(1),
        }
    }

    /// Misfire probability for a weapon in the given `condition` (xray
    /// `CWeapon::GetConditionMisfireProbability`, the Peacemaker 4-key linear
    /// formula `misfire_start_condition`/`misfire_start_prob`/
    /// `misfire_end_condition`/`misfire_end_prob`; the legacy
    /// `misfire_probability`/`misfire_condition_k` formula is not modelled
    /// because every GW weapon config defines the 4 keys). The result is
    /// clamped to `0..=SHOT_MISFIRE_MAX_PROB` and is `0` when `use_condition`
    /// is off or the condition is above `misfire_start_condition`.
    pub fn misfire_probability(&self, condition: f32) -> f32 {
        if !self.use_condition {
            return 0.0;
        }
        let condition = condition.clamp(0.0, 1.0);
        if condition > self.misfire_start_condition {
            return 0.0;
        }
        if condition < self.misfire_end_condition {
            return self.misfire_end_prob.clamp(0.0, SHOT_MISFIRE_MAX_PROB);
        }
        let span = self.misfire_start_condition - self.misfire_end_condition;
        let mis = if span > 0.0 {
            self.misfire_start_prob
                + (self.misfire_start_condition - condition)
                    * (self.misfire_end_prob - self.misfire_start_prob)
                    / span
        } else if self.misfire_start_condition > 0.0 {
            // xray divides by `misfireStartCondition` when start == end.
            self.misfire_start_prob
                + (self.misfire_start_condition - condition)
                    * (self.misfire_end_prob - self.misfire_start_prob)
                    / self.misfire_start_condition
        } else {
            // xray would divide 0 by 0 here; an all-zero config never jams.
            self.misfire_start_prob
        };
        mis.clamp(0.0, SHOT_MISFIRE_MAX_PROB)
    }

    /// Spread multiplier from wear (xray
    /// `CWeapon::GetConditionDispersionFactor`: `1 + factor * (1 - condition)`),
    /// clamped `>= 0`; `1.0` when `use_condition` is off.
    pub fn condition_dispersion_factor(&self, condition: f32) -> f32 {
        if !self.use_condition {
            return 1.0;
        }
        (1.0 + self.fire_dispersion_condition_factor * (1.0 - condition.clamp(0.0, 1.0))).max(0.0)
    }

    /// Damage multiplier from wear (GWE extension, `damage_condition_factor`:
    /// `1 - factor * (1 - condition)`), clamped `>= 0`; `1.0` when the factor
    /// is `0` or `use_condition` is off.
    pub fn condition_damage_factor(&self, condition: f32) -> f32 {
        if !self.use_condition {
            return 1.0;
        }
        (1.0 - self.damage_condition_factor * (1.0 - condition.clamp(0.0, 1.0))).max(0.0)
    }

    /// Tick a running tri-state reload ends when its current `Start`/`Mid`
    /// stage ends at `stage_end` and `rounds_left` rounds are still to feed
    /// (the current `Mid` feeds one of them).
    pub(crate) fn tri_state_end_tick(&self, stage_end: u64, rounds_left: u32) -> u64 {
        let mid = self.reload_mid_ticks.max(1);
        let end_ticks = self.reload_end_ticks.max(1);
        let remaining = u64::from(rounds_left.saturating_sub(1));
        stage_end
            .saturating_add(mid.saturating_mul(remaining))
            .saturating_add(end_ticks)
    }
}

/// State of one registered shooter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shooter {
    /// Caller-provided identity (e.g. player/peer entity id).
    pub id: u64,
    /// Network peer that owns the shooter.
    pub peer: u32,
    /// Agent index of the shooter body (`NO_ACTOR` = none).
    pub actor: u32,
    /// Rounds left in the magazine.
    pub magazine: u32,
    /// Rounds left in the reserve.
    pub reserve: u32,
    /// Weapon parameters.
    pub config: ShotWeaponConfig,
    /// SplitMix64 state of this shooter's RNG stream.
    pub rng: u64,
    /// Earliest tick of the next shot.
    pub next_fire_tick: u64,
    /// Tick the running reload ends (`NO_TICK` = not reloading).
    pub reload_end_tick: u64,
    /// Weapon condition (`0..=1`, xray `CInventoryItem::m_fCondition`: 1 = new,
    /// 0 = worn out; clamped by wear and repair).
    pub condition: f32,
    /// Jammed weapon flag (xray `CWeapon::bMisfire`): blocks fire until a
    /// reload clears it (`JamCleared` / `Reloaded`).
    pub misfire: bool,
    /// Misfires (jams) that happened to this shooter.
    pub misfires: u32,
    /// Current reload stage (`ShotReloadStage::None` = not reloading).
    pub reload_stage: ShotReloadStage,
    /// Tick the current reload stage ends.
    pub reload_stage_end_tick: u64,
    /// Rounds still to feed in a tri-state reload (0 in single-stage mode).
    pub reload_rounds_left: u32,
    /// The running reload only clears a jam (xray `eUnMisfire`): no ammo moves.
    pub reload_clear_jam: bool,
    /// Current recoil angle (degrees).
    pub recoil_deg: f32,
    /// Tick of the last fired shot.
    pub last_shot_tick: u64,
    /// Shots fired by this shooter.
    pub shots: u32,
    /// Shots of this shooter that damaged an agent.
    pub hits: u32,
}

/// Kind of fire command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShotCommandKind {
    /// Fire one round.
    Fire,
    /// Start a reload.
    Reload,
    /// Cancel a running reload (weapon switch/holster).
    CancelReload,
}

/// One queued shot command (processed FIFO by the next tick).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShotCommand {
    /// Fire or reload.
    pub kind: ShotCommandKind,
    /// Shooter slot returned by [`WorldSim::add_shooter`].
    pub shooter: u32,
    /// Ray origin (shooter eye/muzzle, metres).
    pub origin: [f32; 3],
    /// Ray direction (normalized internally; zero = aim at `target`).
    pub direction: [f32; 3],
    /// Optional target agent index (aim hint and hit expectation).
    pub target: Option<u32>,
}

impl ShotCommand {
    /// Fire command with an explicit origin and direction.
    pub fn fire(shooter: u32, origin: [f32; 3], direction: [f32; 3]) -> Self {
        Self {
            kind: ShotCommandKind::Fire,
            shooter,
            origin,
            direction,
            target: None,
        }
    }

    /// Fire command aimed at agent `target`'s eye (direction derived at fire time).
    pub fn fire_at(shooter: u32, origin: [f32; 3], target: u32) -> Self {
        Self {
            kind: ShotCommandKind::Fire,
            shooter,
            origin,
            direction: [0.0; 3],
            target: Some(target),
        }
    }

    /// Reload command.
    pub fn reload(shooter: u32) -> Self {
        Self {
            kind: ShotCommandKind::Reload,
            shooter,
            origin: [0.0; 3],
            direction: [0.0; 3],
            target: None,
        }
    }

    /// Cancel-reload command (weapon switch/holster).
    pub fn cancel_reload(shooter: u32) -> Self {
        Self {
            kind: ShotCommandKind::CancelReload,
            shooter,
            origin: [0.0; 3],
            direction: [0.0; 3],
            target: None,
        }
    }
}

/// Why a command was rejected (no round consumed, no RNG draw).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShotReject {
    /// The shooter slot does not exist.
    UnknownShooter,
    /// The fire cooldown has not elapsed yet.
    Cooldown,
    /// A reload is in progress.
    Reloading,
    /// Nothing to reload (magazine full or reserve empty).
    NothingToReload,
    /// Non-finite origin or zero-length direction.
    BadDirection,
    /// The command queue was full.
    QueueFull,
    /// A reload-cancel command while no reload is running.
    NotReloading,
    /// A deadline (reload end, reload stage end or the next fire tick) does
    /// not fit the simulation timeline: the tick arithmetic would reach the
    /// [`NO_TICK`] sentinel or overflow (plan 72 S4).
    DeadlineOverflow,
    /// No bullet ids are left (`next_bullet_id` reached `u64::MAX`): the shot
    /// is refused before a round, the RNG or a cooldown is spent (plan 72 S4).
    BulletIdExhausted,
}

/// Why a shooter registration was refused (plan 72 S4): every refusal is a
/// separate result and nothing was registered or mutated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShotRegisterError {
    /// Every shooter slot ([`SHOT_MAX_SHOOTERS`]) is occupied: the 65th
    /// shooter is refused instead of being silently dropped.
    TableFull,
    /// Another registered shooter already carries this caller id.
    DuplicateId(u64),
    /// The owner actor index is outside the world's agents (or outside the
    /// `u32` actor range).
    UnknownActor(u32),
    /// The weapon config or the resulting shooter record violates the shot
    /// invariants.
    InvalidState(String),
}

/// What a bullet ended on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BulletKind {
    /// Nothing was hit within the weapon range.
    Miss,
    /// Static level geometry stopped the bullet.
    LevelImpact,
    /// An agent capsule stopped the bullet.
    ActorHit,
}

/// One bullet record kept in the bounded pool for render/network consumers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BulletRecord {
    /// Monotonic bullet id (starts at 1).
    pub id: u64,
    /// Tick the bullet was fired.
    pub tick: u64,
    /// Shooter slot.
    pub shooter: u32,
    /// Ray origin (shooter eye/muzzle).
    pub origin: [f32; 3],
    /// Ray end (hit point or `origin + direction * range`).
    pub end: [f32; 3],
    /// What the bullet ended on.
    pub kind: BulletKind,
    /// Deterministic FX seed (spread draws) for tracers/impacts.
    pub seed: u32,
    /// Agent index hit (`ActorHit` only).
    pub target: Option<u32>,
    /// Damage actually applied (0 for miss / level / dead body).
    pub damage: f32,
}

impl Default for BulletRecord {
    fn default() -> Self {
        Self {
            id: 0,
            tick: 0,
            shooter: 0,
            origin: [0.0; 3],
            end: [0.0; 3],
            kind: BulletKind::Miss,
            seed: 0,
            target: None,
            damage: 0.0,
        }
    }
}

/// Deterministic gameplay event emitted by the shot manager.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ShotEvent {
    /// A round was fired.
    ShotFired {
        /// Stable across flight, event batches and intervening shots.
        bullet: u64,
        tick: u64,
        shooter: u32,
        actor: Option<u32>,
        origin: [f32; 3],
        direction: [f32; 3],
        seed: u32,
        ammo: u32,
    },
    /// A bullet ended on the level, an agent or nothing.
    BulletImpact {
        tick: u64,
        shooter: u32,
        bullet: u64,
        normal: Option<[f32; 3]>,
        surface: Option<gwe_physics::ImpactSurface>,
        kind: BulletKind,
        point: [f32; 3],
        target: Option<u32>,
    },
    /// A bullet damaged an agent.
    Damage {
        tick: u64,
        shooter: u32,
        target: u32,
        amount: f32,
        hp_before: f32,
        hp_after: f32,
        killed: bool,
    },
    /// A reload started.
    ReloadStarted {
        tick: u64,
        shooter: u32,
        reload_end_tick: u64,
    },
    /// A reload completed and moved rounds into the magazine.
    Reloaded {
        tick: u64,
        shooter: u32,
        magazine: u32,
        reserve: u32,
    },
    /// A fire command hit an empty magazine.
    DryFire {
        tick: u64,
        shooter: u32,
        actor: Option<u32>,
    },
    /// A command was rejected.
    Rejected {
        tick: u64,
        shooter: u32,
        reason: ShotReject,
    },
    /// The weapon misfired (jammed): no round, no bullet, cooldown consumed.
    Misfire {
        tick: u64,
        shooter: u32,
        actor: Option<u32>,
        condition: f32,
        probability: f32,
    },
    /// A fire command on a jammed weapon (empty click, no round, no cooldown).
    Jammed {
        tick: u64,
        shooter: u32,
        actor: Option<u32>,
    },
    /// A reload entered a new stage (tri-state reload only).
    ReloadStage {
        tick: u64,
        shooter: u32,
        stage: ShotReloadStage,
        reload_end_tick: u64,
    },
    /// A reload was cancelled (weapon switch/holster); rounds already fed in a
    /// tri-state reload stay in the magazine.
    ReloadCancelled {
        tick: u64,
        shooter: u32,
        stage: ShotReloadStage,
        magazine: u32,
        reserve: u32,
    },
    /// A jam was cleared by a reload that moves no ammo (xray `eUnMisfire`).
    JamCleared {
        tick: u64,
        shooter: u32,
        magazine: u32,
        reserve: u32,
    },
    /// The weapon condition changed (repair / `set_condition`).
    ConditionChanged {
        tick: u64,
        shooter: u32,
        condition_before: f32,
        condition_after: f32,
    },
}

/// Explicit statistics of the shot manager.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShotStats {
    /// Commands accepted into the queue.
    pub commands: u64,
    /// Commands processed by the tick phase.
    pub processed: u64,
    /// Bullets fired.
    pub shots: u64,
    /// Bullets that damaged an agent.
    pub hits: u64,
    /// Bullets that hit nothing within range.
    pub misses: u64,
    /// Bullets stopped by static level geometry.
    pub level_impacts: u64,
    /// Sum of damage applied.
    pub damage_total: f64,
    /// Agents killed by shots.
    pub kills: u64,
    /// Fire commands on an empty magazine.
    pub dry_fires: u64,
    /// Reloads started.
    pub reloads_started: u64,
    /// Reloads completed.
    pub reloads_done: u64,
    /// Rejected commands (all reasons).
    pub rejected: u64,
    /// Rejected commands caused by the fire cooldown.
    pub cooldown_rejects: u64,
    /// Bullet records evicted from the bounded pool.
    pub bullets_evicted: u64,
    /// Events dropped because the event queue was full.
    pub events_dropped: u64,
    /// Commands dropped because the command queue was full.
    pub queue_dropped: u64,
    /// Ticks the shot phase ran.
    pub phase_ticks: u64,
    /// Accumulated wall time of the shot phase (nanoseconds).
    pub phase_ns_sum: u64,
    /// Misfires (jams) that happened.
    pub misfires: u64,
    /// Fire commands on a jammed weapon (blocked clicks).
    pub jam_clicks: u64,
    /// Jams cleared by a reload (`JamCleared`).
    pub jams_cleared: u64,
    /// Reloads cancelled by a command (weapon switch/holster).
    pub reloads_cancelled: u64,
    /// Reload stage transitions (tri-state reload `Start`/`Mid`/`End`).
    pub reload_stages: u64,
    /// Condition increases (repairs / `set_condition` upward).
    pub repairs: u64,
    /// Sum of condition restored by repairs.
    pub condition_restored: f32,
}

/// Public shot-manager diagnostics snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShotSummary {
    /// Registered shooters.
    pub shooters: usize,
    /// Commands waiting for the next tick.
    pub pending_commands: usize,
    /// Undrained events.
    pub pending_events: usize,
    /// Bullet records in the pool.
    pub bullets: usize,
    /// The manager was used (snapshot section is written).
    pub dirty: bool,
    /// Accumulated statistics.
    pub stats: ShotStats,
    /// Average shot phase time per measured tick (microseconds).
    pub phase_avg_us: f64,
}

/// Outcome of one fire command after the ammo/cooldown/RNG checks.
pub(crate) enum FireDecision {
    /// The round was consumed: resolve the hitscan along `direction`.
    Fire {
        bullet_id: u64,
        direction: Vec3,
        seed: u32,
        damage: f32,
        range: f32,
        shooter_actor: Option<usize>,
    },
    /// Empty magazine: no round, no RNG draw.
    DryFire,
    /// The weapon misfired (jammed): no round, no bullet, cooldown consumed.
    Misfire,
    /// Fire on an already jammed weapon: click, no round, no RNG, no cooldown.
    Jammed,
    /// Fire press during the `Mid` stage of a tri-state reload closed the
    /// weapon: no shot, no rejection.
    Interrupted,
    /// Command rejected, nothing consumed.
    Rejected,
}
