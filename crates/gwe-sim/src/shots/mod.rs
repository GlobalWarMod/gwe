//! Shot/Bullet Manager simulation core: weapon fire, ammo, reload, hitscan
//! bullets, hits, damage and deterministic gameplay events.
//!
//! This module is the **simulation half** of the Shot/Bullet Manager; the
//! render half lives in `gwe-render` (`bullet_fx.rs`, tracers/flashes/impacts)
//! and the network/app wiring (player input, intents, event replication, sound)
//! consumes the queue/records exposed here. It is deterministic, has no
//! render/app dependency and costs nothing when no shot commands are fed.
//!
//! # Model
//!
//! * **Shooter** — registered with [`WorldSim::add_shooter`] (caller `id`,
//!   `peer`, optional `actor` agent index, SplitMix64 seed). The actor capsule
//!   is excluded from the shooter's own hitscan and receives the combat
//!   attribution of the hit (`u32::MAX` = external player/peer without an
//!   agent). A world supports at most [`SHOT_MAX_SHOOTERS`] shooters.
//! * **Ammo** — 30-round magazine + 90-round reserve by default
//!   ([`ShotWeaponConfig::new`]): a fire consumes one round, a reload moves
//!   `min(cap - magazine, reserve)` rounds from the reserve after
//!   `reload_ticks`.
//! * **Commands** — [`ShotCommand::fire`] / [`ShotCommand::fire_at`] /
//!   [`ShotCommand::reload`] are queued with [`WorldSim::queue_shot`] (bounded
//!   FIFO queue, [`SHOT_COMMAND_CAP`]) and processed in order by the next
//!   [`WorldSim::tick`]. The tick phase only runs while the queue or a reload
//!   timer is active ([`ShotManager::active`]): a world without shot commands
//!   is bit-identical to the pre-shots build.
//! * **Cooldown / dry fire / reload** — a fire before `next_fire_tick` is
//!   rejected (`Cooldown`), a fire during a reload is rejected (`Reloading`),
//!   a fire with an empty magazine emits `DryFire` (no round, no RNG draw, no
//!   cooldown). Reload completion happens at the start of the tick phase.
//! * **Spread / recoil** — two SplitMix64 draws per shot (azimuth, radius)
//!   inside the cone `spread_deg + recoil_deg`; recoil grows by
//!   `recoil_step_deg` per shot up to `recoil_max_deg` and resets after
//!   [`SHOT_RECOIL_RESET_TICKS`] without a shot.
//! * **Hitscan** — one `PhysicsWorld::cast_ray_excluding` from the command
//!   origin along the jittered direction up to `range` with the shooter's own
//!   capsule excluded (the same raycast the `--combat` LOS/fire code uses): a
//!   character capsule resolves to an agent, static geometry is a level
//!   impact, nothing within range is a miss. Dead agents keep their capsule:
//!   the bullet stops on the body without damage.
//! * **Damage** — applied through the existing combat/health path
//!   (`combat_set_hp` / `combat_on_damaged` / `combat_kill`): with `--combat`
//!   and a shooter actor the hit runs the full reaction path (reveal, panic,
//!   squad alert); otherwise it is the same minimal authoritative path as
//!   `apply_net_damage`.
//! * **Bullet records** — ring pool of [`SHOT_BULLET_POOL`] records (origin,
//!   end, kind, seed, target, damage) for render/network consumers, oldest
//!   evicted and counted in [`ShotStats::bullets_evicted`].
//! * **Events** — bounded queue ([`SHOT_EVENT_CAP`]) of [`ShotEvent`]s drained
//!   by the caller (`drain_shot_events_into` / `shot_events`); overflow is
//!   counted in [`ShotStats::events_dropped`].
//! * **Snapshot** — additive optional section 8 (`Shots`) written only once
//!   the manager was used (`dirty`), so worlds without shot commands keep the
//!   7-section snapshot and old `GWESNAP` v2 files load unchanged. Shooter
//!   state, RNG, timers and stats are saved; transient bullet records, queued
//!   commands and undrained events are not (like Lua events).
//! * **Determinism** — no clock, no `thread_rng`, no map iteration: every draw
//!   comes from the per-shooter SplitMix64 stream and processing is strictly
//!   FIFO/shooter-index order.
//! * **Zero per-tick churn** — the command/event buffers keep their capacity
//!   between ticks and the bullet pool is preallocated; a shot allocates
//!   nothing.

use super::*;

mod types;
pub use types::*;
mod world;

/// Magazine size of the default weapon (rounds).
pub const SHOT_MAGAZINE: u32 = 30;
/// Initial reserve ammo of the default weapon (rounds).
pub const SHOT_RESERVE: u32 = 90;
/// Default damage per bullet hit.
pub const SHOT_DAMAGE: f32 = 20.0;
/// Default maximum hitscan range (metres).
pub const SHOT_RANGE: f32 = 60.0;
/// Default shot interval (seconds, 0.1 s = 6 ticks at 60 Hz).
pub const SHOT_INTERVAL_SECS: f32 = 0.1;
/// Default reload duration (seconds, 2 s = 120 ticks at 60 Hz).
pub const SHOT_RELOAD_SECS: f32 = 2.0;
/// Default base spread cone half-angle (degrees).
pub const SHOT_SPREAD_DEG: f32 = 0.6;
/// Default recoil added per shot (degrees).
pub const SHOT_RECOIL_STEP_DEG: f32 = 0.35;
/// Default recoil cap (degrees).
pub const SHOT_RECOIL_MAX_DEG: f32 = 2.5;
/// Ticks without a shot after which recoil resets to zero.
pub const SHOT_RECOIL_RESET_TICKS: u64 = 45;
/// Capacity of the bullet-record ring pool (oldest evicted).
pub const SHOT_BULLET_POOL: usize = 256;
/// Capacity of the queued command buffer.
pub const SHOT_COMMAND_CAP: usize = 256;
/// Capacity of the pending event queue.
pub const SHOT_EVENT_CAP: usize = 4096;
/// Maximum number of registered shooters.
pub const SHOT_MAX_SHOOTERS: usize = 64;
/// Sentinel of `Shooter::actor` (external shooter without an agent body).
pub const NO_ACTOR: u32 = u32::MAX;
/// Sentinel of `Shooter::reload_end_tick` (not reloading).
pub const NO_TICK: u64 = u64::MAX;
/// Snapshot section id of the optional `Shots` section.
pub const SECTION_SHOTS: u32 = 8;
/// Version of the `Shots` section payload.
pub(crate) const SHOTS_SECTION_VERSION: u32 = 1;

/// Shot manager state: shooters, queues, bullet pool and statistics.
pub struct ShotManager {
    /// Tick rate the default weapon was tuned for.
    pub hz: u32,
    /// Registered shooters (slot index = command `shooter`).
    pub shooters: Vec<Shooter>,
    /// Pending commands (FIFO; capacity reused between ticks).
    commands: Vec<ShotCommand>,
    /// Pending events for the caller/network (capacity reused).
    events: Vec<ShotEvent>,
    /// Preallocated bullet-record ring pool.
    bullets: Vec<BulletRecord>,
    /// Index of the oldest record when the pool is full.
    bullet_head: usize,
    /// Number of live records in the pool.
    bullet_len: usize,
    /// Next bullet id.
    next_bullet_id: u64,
    /// Shooters with a reload in progress (keeps `active` O(1)).
    reloading: usize,
    /// Default weapon config of new shooters.
    default_config: ShotWeaponConfig,
    /// Statistics.
    pub stats: ShotStats,
    /// Any state changed from the fresh manager (snapshot section gate).
    dirty: bool,
}

impl ShotManager {
    /// Fresh empty manager tuned for `hz`.
    pub fn new(hz: u32) -> Self {
        let hz = hz.max(1);
        Self {
            hz,
            shooters: Vec::new(),
            commands: Vec::new(),
            events: Vec::with_capacity(256),
            bullets: vec![BulletRecord::default(); SHOT_BULLET_POOL],
            bullet_head: 0,
            bullet_len: 0,
            next_bullet_id: 1,
            reloading: 0,
            default_config: ShotWeaponConfig::new(hz),
            stats: ShotStats::default(),
            dirty: false,
        }
    }

    /// Whether the tick phase has work to do (queued commands or reloads).
    #[inline]
    pub fn active(&self) -> bool {
        !self.commands.is_empty() || self.reloading > 0
    }

    /// Whether the manager was used at least once (snapshot section gate).
    #[inline]
    pub fn dirty(&self) -> bool {
        self.dirty
    }

    /// Registers a shooter with the default weapon; returns its slot.
    pub fn add_shooter(&mut self, id: u64, peer: u32, actor: Option<usize>, seed: u64) -> u32 {
        self.add_shooter_with(id, peer, actor, seed, self.default_config)
    }

    /// Registers a shooter with an explicit weapon config; returns its slot
    /// (`u32::MAX` when the shooter table is full).
    pub fn add_shooter_with(
        &mut self,
        id: u64,
        peer: u32,
        actor: Option<usize>,
        seed: u64,
        config: ShotWeaponConfig,
    ) -> u32 {
        if self.shooters.len() >= SHOT_MAX_SHOOTERS {
            return u32::MAX;
        }
        let actor_raw = match actor {
            Some(a) => a as u32,
            None => NO_ACTOR,
        };
        // Seed 0 derives a stable state from the identity fields.
        let rng = if seed != 0 {
            seed
        } else {
            0x9E37_79B9_7F4A_7C15u64
                ^ id.wrapping_mul(0xD1B5_4A32_D192_ED03)
                ^ ((peer as u64) << 32)
                ^ (actor_raw as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9)
        };
        let slot = self.shooters.len() as u32;
        self.shooters.push(Shooter {
            id,
            peer,
            actor: actor_raw,
            magazine: config.magazine_cap,
            reserve: config.reserve_cap,
            config,
            rng,
            next_fire_tick: 0,
            reload_end_tick: NO_TICK,
            recoil_deg: 0.0,
            last_shot_tick: 0,
            shots: 0,
            hits: 0,
        });
        self.dirty = true;
        slot
    }

    /// Queues a command; returns `false` when the queue is full.
    pub fn queue_command(&mut self, cmd: ShotCommand, tick: u64) -> bool {
        if self.commands.len() >= SHOT_COMMAND_CAP {
            self.stats.queue_dropped += 1;
            self.push_event(ShotEvent::Rejected {
                tick,
                shooter: cmd.shooter,
                reason: ShotReject::QueueFull,
            });
            return false;
        }
        self.commands.push(cmd);
        self.stats.commands += 1;
        self.dirty = true;
        true
    }

    /// Queued commands not processed yet.
    #[inline]
    pub fn pending_commands(&self) -> usize {
        self.commands.len()
    }

    /// Undrained events.
    #[inline]
    pub fn events(&self) -> &[ShotEvent] {
        &self.events
    }

    /// Clears the undrained events (keeps the allocation).
    pub fn clear_events(&mut self) {
        self.events.clear();
    }

    /// Number of live bullet records in the pool.
    #[inline]
    pub fn bullet_count(&self) -> usize {
        self.bullet_len
    }

    /// Iterates the bullet pool oldest → newest.
    pub fn bullets(&self) -> impl Iterator<Item = &BulletRecord> {
        let cap = self.bullets.len();
        let start = if self.bullet_len < cap { 0 } else { self.bullet_head };
        (0..self.bullet_len).map(move |k| &self.bullets[(start + k) % cap])
    }

    /// Newest bullet record in the pool.
    pub fn latest_bullet(&self) -> Option<&BulletRecord> {
        if self.bullet_len == 0 {
            return None;
        }
        let cap = self.bullets.len();
        let idx = (self.bullet_head + self.bullet_len - 1) % cap;
        Some(&self.bullets[idx])
    }

    /// Pushes a bullet record into the bounded ring pool (oldest evicted).
    pub(crate) fn push_bullet(&mut self, rec: BulletRecord) {
        let cap = self.bullets.len();
        if self.bullet_len < cap {
            let idx = (self.bullet_head + self.bullet_len) % cap;
            self.bullets[idx] = rec;
            self.bullet_len += 1;
        } else {
            self.bullets[self.bullet_head] = rec;
            self.bullet_head = (self.bullet_head + 1) % cap;
            self.stats.bullets_evicted += 1;
        }
    }

    /// Pushes one event into the bounded event queue.
    pub(crate) fn push_event(&mut self, ev: ShotEvent) {
        if self.events.len() < SHOT_EVENT_CAP {
            self.events.push(ev);
        } else {
            self.stats.events_dropped += 1;
        }
    }

    /// Rejects one command: counts it and queues a `Rejected` event.
    fn reject(&mut self, shooter: u32, reason: ShotReject, tick: u64) {
        self.stats.rejected += 1;
        if reason == ShotReject::Cooldown {
            self.stats.cooldown_rejects += 1;
        }
        self.push_event(ShotEvent::Rejected {
            tick,
            shooter,
            reason,
        });
    }

    /// Validates a fire command against ammo/cooldown/reload, consumes one
    /// round, draws the deterministic spread and queues `ShotFired` (or
    /// `DryFire` / `Rejected`). The hitscan itself is resolved by the caller.
    pub(crate) fn resolve_fire(
        &mut self,
        shooter_idx: u32,
        origin: Vec3,
        direction: Vec3,
        tick: u64,
    ) -> FireDecision {
        let idx = shooter_idx as usize;
        if idx >= self.shooters.len() {
            self.reject(shooter_idx, ShotReject::UnknownShooter, tick);
            return FireDecision::Rejected;
        }
        if self.shooters[idx].reload_end_tick != NO_TICK {
            self.reject(shooter_idx, ShotReject::Reloading, tick);
            return FireDecision::Rejected;
        }
        if tick < self.shooters[idx].next_fire_tick {
            self.reject(shooter_idx, ShotReject::Cooldown, tick);
            return FireDecision::Rejected;
        }
        let Some(dir) = direction.try_normalize() else {
            self.reject(shooter_idx, ShotReject::BadDirection, tick);
            return FireDecision::Rejected;
        };
        if !origin.is_finite() {
            self.reject(shooter_idx, ShotReject::BadDirection, tick);
            return FireDecision::Rejected;
        }
        if self.shooters[idx].magazine == 0 {
            let actor = (self.shooters[idx].actor != NO_ACTOR)
                .then_some(self.shooters[idx].actor);
            self.stats.dry_fires += 1;
            self.push_event(ShotEvent::DryFire {
                tick,
                shooter: shooter_idx,
                actor,
            });
            return FireDecision::DryFire;
        }
        // State transition (scoped borrow of the shooter).
        let (jittered, seed, damage, range, ammo, actor_raw) = {
            let s = &mut self.shooters[idx];
            if tick.saturating_sub(s.last_shot_tick) >= SHOT_RECOIL_RESET_TICKS {
                s.recoil_deg = 0.0;
            }
            let cone_deg = (s.config.spread_deg + s.recoil_deg).max(0.0);
            let (jittered, seed) = spread_direction(dir, cone_deg.to_radians(), &mut s.rng);
            s.recoil_deg = (s.recoil_deg + s.config.recoil_step_deg).min(s.config.recoil_max_deg);
            s.magazine -= 1;
            s.shots = s.shots.saturating_add(1);
            s.last_shot_tick = tick;
            s.next_fire_tick = tick.saturating_add(s.config.interval_ticks.max(1));
            (
                jittered,
                seed,
                s.config.damage,
                s.config.range,
                s.magazine,
                s.actor,
            )
        };
        let actor = (actor_raw != NO_ACTOR).then_some(actor_raw);
        self.stats.shots += 1;
        self.push_event(ShotEvent::ShotFired {
            tick,
            shooter: shooter_idx,
            actor,
            origin: origin.to_array(),
            direction: jittered.to_array(),
            seed,
            ammo,
        });
        FireDecision::Fire {
            direction: jittered,
            seed,
            damage,
            range,
            shooter_actor: actor.map(|a| a as usize),
        }
    }

    /// Validates a reload command and starts the reload timer.
    pub(crate) fn resolve_reload(&mut self, shooter_idx: u32, tick: u64) -> bool {
        let idx = shooter_idx as usize;
        if idx >= self.shooters.len() {
            self.reject(shooter_idx, ShotReject::UnknownShooter, tick);
            return false;
        }
        let s = &self.shooters[idx];
        if s.reload_end_tick != NO_TICK {
            self.reject(shooter_idx, ShotReject::Reloading, tick);
            return false;
        }
        if s.magazine >= s.config.magazine_cap || s.reserve == 0 {
            self.reject(shooter_idx, ShotReject::NothingToReload, tick);
            return false;
        }
        let end = tick.saturating_add(s.config.reload_ticks.max(1));
        self.shooters[idx].reload_end_tick = end;
        self.reloading += 1;
        self.stats.reloads_started += 1;
        self.push_event(ShotEvent::ReloadStarted {
            tick,
            shooter: shooter_idx,
            reload_end_tick: end,
        });
        true
    }

    /// Completes every reload whose timer elapsed at `tick` (shooter order).
    pub(crate) fn advance_reloads(&mut self, tick: u64) {
        if self.reloading == 0 {
            return;
        }
        for i in 0..self.shooters.len() {
            let done = {
                let s = &mut self.shooters[i];
                if s.reload_end_tick == NO_TICK || tick < s.reload_end_tick {
                    None
                } else {
                    let need = s
                        .config
                        .magazine_cap
                        .saturating_sub(s.magazine)
                        .min(s.reserve);
                    s.magazine += need;
                    s.reserve -= need;
                    s.reload_end_tick = NO_TICK;
                    Some((s.magazine, s.reserve))
                }
            };
            if let Some((magazine, reserve)) = done {
                self.reloading -= 1;
                self.stats.reloads_done += 1;
                self.push_event(ShotEvent::Reloaded {
                    tick,
                    shooter: i as u32,
                    magazine,
                    reserve,
                });
            }
        }
    }

    /// Resets the phase timing counters (`WorldSim::reset_stats`).
    pub(crate) fn reset_phase_times(&mut self) {
        self.stats.phase_ticks = 0;
        self.stats.phase_ns_sum = 0;
    }

    /// Diagnostics snapshot.
    pub fn summary(&self) -> ShotSummary {
        let phase_avg_us = if self.stats.phase_ticks == 0 {
            0.0
        } else {
            self.stats.phase_ns_sum as f64 / self.stats.phase_ticks as f64 / 1e3
        };
        ShotSummary {
            shooters: self.shooters.len(),
            pending_commands: self.commands.len(),
            pending_events: self.events.len(),
            bullets: self.bullet_len,
            dirty: self.dirty,
            stats: self.stats,
            phase_avg_us,
        }
    }
}

/// Deterministic spread cone around `dir` (unit): two SplitMix64 draws pick a
/// uniform point of the tangent disc of radius `tan(cone_rad)`; returns the
/// jittered unit direction and a 32-bit FX seed derived from both draws.
pub(crate) fn spread_direction(dir: Vec3, cone_rad: f32, rng: &mut u64) -> (Vec3, u32) {
    let a = next_u64(rng);
    let b = next_u64(rng);
    let seed = (a as u32) ^ ((a >> 32) as u32) ^ (b as u32);
    if !(cone_rad > 0.0) {
        return (dir, seed);
    }
    let up = if dir.y.abs() > 0.99 {
        Vec3::new(1.0, 0.0, 0.0)
    } else {
        Vec3::new(0.0, 1.0, 0.0)
    };
    let right = dir.cross(up).normalize_or_zero();
    let up2 = right.cross(dir).normalize_or_zero();
    let u1 = ((a >> 40) as f32) / ((1u32 << 24) as f32);
    let u2 = ((b >> 40) as f32) / ((1u32 << 24) as f32);
    let phi = std::f32::consts::TAU * u1;
    let r = u2.sqrt() * cone_rad.tan();
    let (sin_phi, cos_phi) = phi.sin_cos();
    let out = (dir + right * (cos_phi * r) + up2 * (sin_phi * r)).normalize_or_zero();
    if out.length_squared() > 0.5 {
        (out, seed)
    } else {
        (dir, seed)
    }
}

#[cfg(test)]
mod tests;
