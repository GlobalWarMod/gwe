//! Data types of the Shot/Bullet Manager simulation core.

use super::*;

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
        }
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
        direction: Vec3,
        seed: u32,
        damage: f32,
        range: f32,
        shooter_actor: Option<usize>,
    },
    /// Empty magazine: no round, no RNG draw.
    DryFire,
    /// Command rejected, nothing consumed.
    Rejected,
}
