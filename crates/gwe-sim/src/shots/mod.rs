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
//!
//! # Wear, misfire, repair and reload stages (xray parity)
//!
//! * **Condition** — `Shooter::condition` (`0..=1`, xray `m_fCondition`: 1 =
//!   new): each shot loses `condition_shot_dec` (xray `ChangeCondition`,
//!   clamped), spread is multiplied by `1 + fire_dispersion_condition_factor *
//!   (1 - condition)` (xray `GetConditionDispersionFactor`) and damage by
//!   `1 - damage_condition_factor * (1 - condition)` (GWE extension, default
//!   off). `use_condition = false` disables wear, misfire and both factors;
//!   the default config has zero wear and zero factors, so the weapon behaves
//!   exactly as before.
//! * **Misfire** — xray `GetConditionMisfireProbability` (Peacemaker 4-key
//!   linear formula) + `CheckForMisfire`: one SplitMix64 draw per shot (only
//!   when the probability is > 0, so default weapons keep the RNG stream). A
//!   misfire jams the weapon (`Shooter::misfire`, xray `bMisfire`), consumes
//!   the cooldown but no round and no bullet (`ShotEvent::Misfire`); a fire on
//!   a jammed weapon is a click (`ShotEvent::Jammed`, no cooldown). A reload
//!   clears the jam: with rounds left it only clears the jam (xray
//!   `eUnMisfire` → `JamCleared`), with an empty magazine it reloads and
//!   clears the jam (`Reloaded`).
//! * **Repair** — `ShotManager::set_condition` / `repair` (xray
//!   `SetCondition`/`ChangeCondition`, `RepairEffect_CurItem`), clamped to
//!   `0..=1` and to `condition_repair_cap` for `ShotRepairType::Limited`;
//!   `ShotRepairType::None` or `use_condition = false` refuse with
//!   `ShotRepairError::NotRepairable`. Events: `ConditionChanged`.
//! * **Reload stages** — `tri_state_reload = true` runs the xray three-stage
//!   reload (`ShotReloadStage::Start` → `Mid` per round → `End`, events
//!   `ReloadStarted`/`ReloadStage`/`Reloaded`); a fire press during `Mid`
//!   closes the weapon (`FireDecision::Interrupted`) and
//!   `ShotCommand::cancel_reload` aborts a reload (weapon switch/holster →
//!   `ReloadCancelled`). The default `tri_state_reload = false` keeps the
//!   legacy single-timer reload of `reload_ticks` (stage `Mid`,
//!   `ReloadStarted` → `Reloaded`).

use super::*;

mod types;
pub use types::*;
mod reload;
mod standalone;
mod wear;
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
/// Default duration of the `Start` stage (open weapon) of a tri-state reload
/// (seconds, 0.5 s = 30 ticks at 60 Hz).
pub const SHOT_RELOAD_START_SECS: f32 = 0.5;
/// Default duration of one `Mid` stage (one round inserted) of a tri-state
/// reload (seconds, 0.5 s = 30 ticks at 60 Hz).
pub const SHOT_RELOAD_MID_SECS: f32 = 0.5;
/// Default duration of the `End` stage (close weapon) of a tri-state reload
/// (seconds, 1.0 s = 60 ticks at 60 Hz).
pub const SHOT_RELOAD_END_SECS: f32 = 1.0;
/// Upper clamp of the misfire probability (xray
/// `GetConditionMisfireProbability`).
pub const SHOT_MISFIRE_MAX_PROB: f32 = 0.99;
/// Snapshot section id of the optional `Shots` section.
pub const SECTION_SHOTS: u32 = 8;
/// Version of the `Shots` section payload (2 = condition/misfire/reload
/// stages and the wear counters; version 1 payloads still load with defaults).
pub(crate) const SHOTS_SECTION_VERSION: u32 = 2;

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
            condition: 1.0,
            misfire: false,
            misfires: 0,
            reload_stage: ShotReloadStage::None,
            reload_stage_end_tick: 0,
            reload_rounds_left: 0,
            reload_clear_jam: false,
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

    /// Records a combat-tick shot in the same bounded event queue as
    /// [`ShotEvent::ShotFired`] (plan 73 E0): the probabilistic ALife combat
    /// path (`combat.rs`) fires without the ShotManager command queue, so
    /// without this its shots would be invisible to sound/FX consumers.
    /// Only an event is pushed: no ShotManager state or statistics change.
    pub(crate) fn push_combat_shot(
        &mut self,
        tick: u64,
        shooter: u32,
        origin: [f32; 3],
        direction: [f32; 3],
    ) {
        self.push_event(ShotEvent::ShotFired {
            tick,
            shooter,
            actor: Some(shooter),
            origin,
            direction,
            seed: 0,
            ammo: 0,
        });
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

    /// Validates a fire command against reload/cooldown/ammo, rolls the
    /// deterministic misfire (xray `CheckForMisfire`), consumes one round,
    /// wears the weapon, draws the deterministic spread and queues `ShotFired`
    /// (or `DryFire` / `Jammed` / `Misfire` / `Rejected`). A fire press during
    /// the `Mid` stage of a tri-state reload closes the weapon instead of
    /// firing (`Interrupted`). The hitscan itself is resolved by the caller.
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
            // xray `CWeaponShotgun::Action`: a fire press during the `InProcess`
            // stage of a tri-state reload adds the current cartridge and closes
            // the weapon instead of firing.
            let s = &self.shooters[idx];
            if s.config.tri_state_reload
                && s.reload_stage == ShotReloadStage::Mid
                && !s.reload_clear_jam
            {
                self.interrupt_reload_mid(shooter_idx, tick);
                return FireDecision::Interrupted;
            }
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
        // Jammed weapon: empty click, no round, no RNG, no cooldown
        // (xray `CWeaponMagazined::FireStart` -> `OnEmptyClick`).
        if self.shooters[idx].misfire {
            let actor = (self.shooters[idx].actor != NO_ACTOR)
                .then_some(self.shooters[idx].actor);
            self.stats.jam_clicks += 1;
            self.push_event(ShotEvent::Jammed {
                tick,
                shooter: shooter_idx,
                actor,
            });
            return FireDecision::Jammed;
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
        // Deterministic misfire roll (xray `CWeapon::CheckForMisfire`): one
        // SplitMix64 draw, and only when the probability is > 0, so the default
        // (misfire-free) weapon keeps the exact pre-wear RNG stream.
        let misfire = {
            let s = &mut self.shooters[idx];
            let condition = if s.config.use_condition {
                s.condition
            } else {
                1.0
            };
            let p = s.config.misfire_probability(condition);
            if p > 0.0 {
                let roll = next_unit_f32(&mut s.rng);
                if roll < p {
                    s.misfire = true;
                    s.misfires = s.misfires.saturating_add(1);
                    s.last_shot_tick = tick;
                    s.next_fire_tick = tick.saturating_add(s.config.interval_ticks.max(1));
                    Some((s.actor, s.condition, p))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((actor_raw, condition, probability)) = misfire {
            let actor = (actor_raw != NO_ACTOR).then_some(actor_raw);
            self.stats.misfires += 1;
            self.push_event(ShotEvent::Misfire {
                tick,
                shooter: shooter_idx,
                actor,
                condition,
                probability,
            });
            return FireDecision::Misfire;
        }
        // State transition (scoped borrow of the shooter).
        let (jittered, seed, damage, range, ammo, actor_raw) = {
            let s = &mut self.shooters[idx];
            if tick.saturating_sub(s.last_shot_tick) >= SHOT_RECOIL_RESET_TICKS {
                s.recoil_deg = 0.0;
            }
            // Wear first, then spread and damage from the worn condition (xray
            // `CWeapon::FireTrace` calls `ChangeCondition` before
            // `GetFireDispersion`).
            if s.config.use_condition {
                let wear = s.config.condition_shot_dec.max(0.0);
                if wear > 0.0 {
                    s.condition = (s.condition - wear).clamp(0.0, 1.0);
                }
            }
            let condition = if s.config.use_condition {
                s.condition
            } else {
                1.0
            };
            let spread = s.config.spread_deg * s.config.condition_dispersion_factor(condition);
            let cone_deg = (spread + s.recoil_deg).max(0.0);
            let (jittered, seed) = spread_direction(dir, cone_deg.to_radians(), &mut s.rng);
            s.recoil_deg = (s.recoil_deg + s.config.recoil_step_deg).min(s.config.recoil_max_deg);
            s.magazine -= 1;
            s.shots = s.shots.saturating_add(1);
            s.last_shot_tick = tick;
            s.next_fire_tick = tick.saturating_add(s.config.interval_ticks.max(1));
            (
                jittered,
                seed,
                s.config.damage * s.config.condition_damage_factor(condition),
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

/// One SplitMix64 draw mapped to `[0, 1)` (top 24 bits, the same convention
/// as the spread draws).
#[inline]
fn next_unit_f32(rng: &mut u64) -> f32 {
    ((next_u64(rng) >> 40) as f32) / ((1u32 << 24) as f32)
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_weapon;
#[cfg(test)]
mod tests_reload;
