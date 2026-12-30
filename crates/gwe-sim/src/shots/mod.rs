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
    pub(crate) flight_segments: Vec<FlightSegment>,
    /// Preallocated bullet-record ring pool.
    bullets: Vec<BulletRecord>,
    /// Index of the oldest record when the pool is full.
    bullet_head: usize,
    /// Number of live records in the pool.
    bullet_len: usize,
    /// Next bullet id.
    next_bullet_id: u64,
    flight_speed: u32,
    flights: Vec<world::Flight>,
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
            flight_segments: Vec::new(),
            bullets: vec![BulletRecord::default(); SHOT_BULLET_POOL],
            bullet_head: 0,
            bullet_len: 0,
            next_bullet_id: 1,
            flight_speed: 0,
            flights: Vec::new(),
            reloading: 0,
            default_config: ShotWeaponConfig::new(hz),
            stats: ShotStats::default(),
            dirty: false,
        }
    }

    /// Whether the tick phase has work to do (queued commands or reloads).
    #[inline]
    pub fn active(&self) -> bool {
        !self.commands.is_empty() || self.reloading > 0 || !self.flights.is_empty()
    }

    /// Whether the manager was used at least once (snapshot section gate).
    #[inline]
    pub fn dirty(&self) -> bool {
        self.dirty
    }

    /// Registers a shooter with the default weapon; returns its slot
    /// (`u32::MAX` when the registration is refused — see
    /// [`Self::try_add_shooter`] for the typed reason).
    pub fn add_shooter(&mut self, id: u64, peer: u32, actor: Option<usize>, seed: u64) -> u32 {
        self.add_shooter_with(id, peer, actor, seed, self.default_config)
    }

    /// Registers a shooter with an explicit weapon config; returns its slot
    /// (`u32::MAX` when the registration is refused — the table-full case,
    /// a duplicate id and an invalid config are separate results of
    /// [`Self::try_add_shooter_with`], plan 72 S4).
    pub fn add_shooter_with(
        &mut self,
        id: u64,
        peer: u32,
        actor: Option<usize>,
        seed: u64,
        config: ShotWeaponConfig,
    ) -> u32 {
        let ctx = ShotInvariantContext::standalone();
        self.try_register(id, peer, actor, seed, config, ctx)
            .unwrap_or(u32::MAX)
    }

    /// Plan 72 S4: registers a shooter with the default weapon through the
    /// shared invariant validator. The table-full case, a duplicate id, an
    /// out-of-range owner actor and an invalid weapon config are separate
    /// errors; nothing is registered or counted on refusal.
    pub fn try_add_shooter(
        &mut self,
        id: u64,
        peer: u32,
        actor: Option<usize>,
        seed: u64,
    ) -> Result<u32, ShotRegisterError> {
        self.try_add_shooter_with(id, peer, actor, seed, self.default_config)
    }

    /// Plan 72 S4: registers a shooter with an explicit weapon config through
    /// the shared invariant validator (see [`Self::try_add_shooter`]).
    pub fn try_add_shooter_with(
        &mut self,
        id: u64,
        peer: u32,
        actor: Option<usize>,
        seed: u64,
        config: ShotWeaponConfig,
    ) -> Result<u32, ShotRegisterError> {
        let ctx = ShotInvariantContext::standalone();
        self.try_register(id, peer, actor, seed, config, ctx)
    }

    /// Shared registration path (plan 72 S4): the candidate record and the
    /// resulting manager state run through [`validate_shot_invariants`]
    /// before any mutation, so a refused registration leaves every counter,
    /// the shooter table and the `dirty` flag untouched. `ctx` carries what
    /// the manager cannot know itself (the world's tick and agent count).
    pub(crate) fn try_register(
        &mut self,
        id: u64,
        peer: u32,
        actor: Option<usize>,
        seed: u64,
        config: ShotWeaponConfig,
        ctx: ShotInvariantContext,
    ) -> Result<u32, ShotRegisterError> {
        if self.shooters.len() >= SHOT_MAX_SHOOTERS {
            return Err(ShotRegisterError::TableFull);
        }
        if self.shooters.iter().any(|s| s.id == id) {
            return Err(ShotRegisterError::DuplicateId(id));
        }
        let actor_raw = match actor {
            Some(a) if a < NO_ACTOR as usize => a as u32,
            Some(a) => {
                return Err(ShotRegisterError::UnknownActor(
                    a.min(u32::MAX as usize) as u32,
                ))
            }
            None => NO_ACTOR,
        };
        if actor_raw != NO_ACTOR {
            if let Some(agents) = ctx.agents {
                if actor_raw as usize >= agents {
                    return Err(ShotRegisterError::UnknownActor(actor_raw));
                }
            }
        }
        // Seed 0 derives a stable state from the identity fields.
        let rng = if seed != 0 {
            seed
        } else {
            0x9E37_79B9_7F4A_7C15u64
                ^ id.wrapping_mul(0xD1B5_4A32_D192_ED03)
                ^ ((peer as u64) << 32)
                ^ (actor_raw as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9)
        };
        let candidate = Shooter {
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
        };
        // Validate the state the registration would produce (the existing
        // shooters plus the candidate) through the same function the
        // snapshot writer and reader use, before any mutation.
        let mut probe: Vec<Shooter> = Vec::with_capacity(self.shooters.len() + 1);
        probe.extend_from_slice(&self.shooters);
        probe.push(candidate);
        validate_shot_invariants(
            &probe,
            self.reloading,
            self.next_bullet_id,
            &self.stats,
            &ctx,
        )
        .map_err(ShotRegisterError::InvalidState)?;
        let slot = self.shooters.len() as u32;
        self.shooters.push(candidate);
        self.dirty = true;
        Ok(slot)
    }

    /// Queues a command; returns `false` when the queue is full or the
    /// command names a shooter slot that is not registered.
    ///
    /// Plan 72 S4: the command is validated against the manager before the
    /// mutation. A command for an unknown slot is refused with a `Rejected`
    /// (`UnknownShooter`) event and never enters the queue, so a snapshot
    /// never carries a command that references a missing owner.
    pub fn queue_command(&mut self, cmd: ShotCommand, tick: u64) -> bool {
        if cmd.shooter as usize >= self.shooters.len() {
            self.reject(cmd.shooter, ShotReject::UnknownShooter, tick);
            return false;
        }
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

    /// Whether the bullet id sequence is exhausted (`next_bullet_id` reached
    /// `u64::MAX`, so no further bullet can be numbered; plan 72 S4).
    #[inline]
    pub fn bullet_ids_exhausted(&self) -> bool {
        self.next_bullet_id == u64::MAX
    }

    /// Allocates the next bullet id; `None` when the sequence is exhausted
    /// (plan 72 S4: checked arithmetic, an increment at the `u64` boundary
    /// cannot wrap or produce a reused id).
    #[inline]
    pub(crate) fn take_bullet_id(&mut self) -> Option<u64> {
        let id = self.next_bullet_id;
        let next = id.checked_add(1)?;
        self.next_bullet_id = next;
        Some(id)
    }

    /// Discard local input that has not reached a tick. In-flight projectiles,
    /// reloads and other shooters belong to the simulation and stay intact.
    pub fn cancel_input(&mut self, shooter: u32) {
        self.commands.retain(|cmd| cmd.shooter != shooter);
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

    /// Collision-checked segments produced by the most recent weapon tick.
    pub fn flight_segments(&self) -> &[FlightSegment] {
        &self.flight_segments
    }

    /// Clears the undrained events (keeps the allocation).
    pub fn clear_events(&mut self) {
        self.events.clear();
        self.flight_segments.clear();
    }

    pub(crate) fn push_flight_segment(&mut self, segment: FlightSegment) {
        if self.flight_segments.len() < SHOT_EVENT_CAP {
            self.flight_segments.push(segment);
        }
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

    /// Pushes one event into the bounded event queue; returns `false` when
    /// the queue is full (the refusal is counted in
    /// [`ShotStats::events_dropped`] and reported back to the caller).
    pub(crate) fn push_event(&mut self, ev: ShotEvent) -> bool {
        if self.events.len() < SHOT_EVENT_CAP {
            self.events.push(ev);
            true
        } else {
            self.stats.events_dropped += 1;
            false
        }
    }

    /// Records one confirmed combat-tick shot (plan 73 E0, plan 98 E1): the
    /// probabilistic ALife combat path fires without the ShotManager command
    /// queue, so without this its shots would be invisible to sound/FX
    /// consumers. Emits the same confirmed fact pair as the bullet paths: one
    /// `ShotFired` (with the shot's deterministic FX seed and remaining
    /// magazine), one bullet record and one `BulletImpact` with a real bullet
    /// id, in that order. Returns `false` when the event queue or the bullet
    /// id sequence cannot accept the fact. Only events, the bullet pool and
    /// the bullet id counter are touched: no ShotManager state or
    /// statistics change.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_combat_shot(
        &mut self,
        tick: u64,
        shooter: u32,
        origin: [f32; 3],
        direction: [f32; 3],
        seed: u32,
        ammo: u32,
        kind: BulletKind,
        end: [f32; 3],
        target: Option<u32>,
        applied_damage: f32,
    ) -> bool {
        // The fact pair needs two event slots: refuse atomically before
        // touching the bullet id or the pool, so a shot is never half
        // delivered.
        if self.events.len() + 2 > SHOT_EVENT_CAP {
            self.stats.events_dropped += 2;
            return false;
        }
        let Some(bullet) = self.take_bullet_id() else {
            return false;
        };
        let fired = self.push_event(ShotEvent::ShotFired {
            bullet,
            tick,
            shooter,
            actor: Some(shooter),
            origin,
            direction,
            seed,
            ammo,
        });
        self.push_bullet(BulletRecord {
            id: bullet,
            tick,
            shooter,
            origin,
            end,
            kind,
            seed,
            target,
            damage: applied_damage,
        });
        let impact = self.push_event(ShotEvent::BulletImpact {
            tick,
            normal: None,
            surface: None,
            shooter,
            bullet,
            kind,
            point: end,
            target,
        });
        fired && impact
    }

    pub(crate) fn last_issued_bullet_id(&self) -> u64 {
        self.next_bullet_id - 1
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
        // Plan 72 S4: the cooldown deadline is computed with checked
        // arithmetic before any mutation. A sum that would reach the
        // `NO_TICK` sentinel (or overflow) is refused instead of silently
        // saturating; no round, no RNG draw and no cooldown is spent.
        let Some(next_fire_tick) = tick
            .checked_add(self.shooters[idx].config.interval_ticks.max(1))
            .filter(|&t| t != NO_TICK)
        else {
            self.reject(shooter_idx, ShotReject::DeadlineOverflow, tick);
            return FireDecision::Rejected;
        };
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
        // Plan 72 S4: an exhausted bullet id sequence refuses the shot before
        // the misfire roll (no RNG draw, no round, no cooldown).
        if self.bullet_ids_exhausted() {
            self.reject(shooter_idx, ShotReject::BulletIdExhausted, tick);
            return FireDecision::Rejected;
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
                    s.next_fire_tick = next_fire_tick;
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
            s.next_fire_tick = next_fire_tick;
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
        let bullet_id = self.take_bullet_id().expect("checked before consuming ammunition");
        self.push_event(ShotEvent::ShotFired {
            bullet: bullet_id,
            tick,
            shooter: shooter_idx,
            actor,
            origin: origin.to_array(),
            direction: jittered.to_array(),
            seed,
            ammo,
        });
        FireDecision::Fire {
            bullet_id,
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

/// Context of one shot-invariant check (plan 72 S4).
///
/// `tick` is the tick the state is observed at: the tick a live world will
/// execute next, which is exactly the tick a snapshot stores, because the
/// world advances `tick` at the end of every tick. A running reload may end —
/// and may end a stage — exactly at that tick (it completes at the start of
/// that tick), so equality is legal; a deadline that already passed is stale
/// and rejected.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShotInvariantContext {
    /// Tick the state is observed at (`None` when the caller has no clock,
    /// e.g. a standalone manager registering a shooter: the "not in the past"
    /// checks are skipped, the internal deadline arithmetic is still checked).
    pub(crate) tick: Option<u64>,
    /// Live agent count of the owning world (`None` when the manager does not
    /// know the world: the owner actor bound cannot be checked).
    pub(crate) agents: Option<usize>,
}

impl ShotInvariantContext {
    /// Context of a standalone manager (no world, no clock).
    pub(crate) fn standalone() -> Self {
        Self {
            tick: None,
            agents: None,
        }
    }
}

impl ShotManager {
    /// Plan 72 S4: validates the whole manager state (unique ids, owner actor
    /// bound, capacities, finiteness and ranges, deadline reachability and
    /// the reload stage / magazine / reserve / jam combinations) through the
    /// shared [`validate_shot_invariants`].
    pub(crate) fn validate_invariants(&self, ctx: &ShotInvariantContext) -> Result<(), String> {
        validate_shot_invariants(
            &self.shooters,
            self.reloading,
            self.next_bullet_id,
            &self.stats,
            ctx,
        )
    }
}

/// Plan 72 S4: the single shot-invariant validator shared by registration
/// ([`ShotManager::try_register`]), snapshot encoding
/// (`WorldSim::encode_shots_section`) and snapshot decoding
/// (`WorldSim::decode_shots_section`), so the three entry points accept
/// exactly the same states.
///
/// Checks: the shooter table capacity, unique caller ids, the owner actor
/// index against the world's agents, the magazine/reserve capacities, the
/// finiteness and ranges of every weapon parameter, the consistency of the
/// per-shooter counters, the reachability of the fire cooldown and of both
/// reload deadlines (checked tick arithmetic) and the allowed combinations
/// of reload stage, magazine/reserve remainder and jam-clear flag.
pub(crate) fn validate_shot_invariants(
    shooters: &[Shooter],
    reloading: usize,
    next_bullet_id: u64,
    stats: &ShotStats,
    ctx: &ShotInvariantContext,
) -> Result<(), String> {
    if shooters.len() > SHOT_MAX_SHOOTERS {
        return Err(format!(
            "Shots state holds {} shooters (limit {SHOT_MAX_SHOOTERS})",
            shooters.len()
        ));
    }
    if next_bullet_id == 0 {
        return Err("Shots state has next_bullet_id 0 (bullet ids start at 1)".to_owned());
    }
    let mut reloading_count = 0usize;
    for (i, s) in shooters.iter().enumerate() {
        validate_shooter(i, s, ctx)?;
        if s.reload_end_tick != NO_TICK {
            reloading_count += 1;
        }
    }
    if reloading != reloading_count {
        return Err(format!(
            "Shots state tracks {reloading} active reload(s) but {reloading_count} shooter(s) are reloading"
        ));
    }
    for (i, s) in shooters.iter().enumerate() {
        if shooters[..i].iter().any(|p| p.id == s.id) {
            return Err(format!(
                "Shots section shooter {i} duplicates shooter id {}",
                s.id
            ));
        }
    }
    validate_shot_stats(stats)
}

/// Validates one shooter record (plan 72 S4, see
/// [`validate_shot_invariants`]).
fn validate_shooter(i: usize, s: &Shooter, ctx: &ShotInvariantContext) -> Result<(), String> {
    // Owner actor bound (`NO_ACTOR` = an external shooter without an agent).
    if s.actor != NO_ACTOR {
        if let Some(agents) = ctx.agents {
            if s.actor as usize >= agents {
                return Err(format!(
                    "Shots section shooter {i} actor {} is out of range ({agents} agents)",
                    s.actor
                ));
            }
        }
    }
    let c = &s.config;
    if s.magazine > c.magazine_cap {
        return Err(format!(
            "Shots section shooter {i} has {} rounds (magazine {})",
            s.magazine, c.magazine_cap
        ));
    }
    if s.reserve > c.reserve_cap {
        return Err(format!(
            "Shots section shooter {i} has {} reserve rounds (cap {})",
            s.reserve, c.reserve_cap
        ));
    }
    if c.magazine_cap == 0 {
        return Err(format!(
            "Shots section shooter {i} has an empty magazine capacity"
        ));
    }
    if s.reload_rounds_left > c.magazine_cap {
        return Err(format!(
            "Shots section shooter {i} reloads {} rounds (magazine {})",
            s.reload_rounds_left, c.magazine_cap
        ));
    }
    let check_field = |what: &str, value: f32, min: f32, max: f32| -> Result<(), String> {
        if !value.is_finite() || value < min || value > max {
            return Err(format!(
                "Shots section shooter {i} has invalid {what} {value} (allowed {min}..={max})"
            ));
        }
        Ok(())
    };
    check_field("damage", c.damage, 0.0, 1.0e6)?;
    if c.damage <= 0.0 {
        return Err(format!(
            "Shots section shooter {i} has non-positive damage {}",
            c.damage
        ));
    }
    check_field("range", c.range, 0.0, 1.0e6)?;
    if c.range <= 0.0 {
        return Err(format!(
            "Shots section shooter {i} has non-positive range {}",
            c.range
        ));
    }
    check_field("spread", c.spread_deg, 0.0, 180.0)?;
    check_field("recoil step", c.recoil_step_deg, 0.0, 180.0)?;
    check_field("recoil max", c.recoil_max_deg, 0.0, 180.0)?;
    check_field("recoil", s.recoil_deg, 0.0, c.recoil_max_deg)?;
    if c.interval_ticks == 0 {
        return Err(format!("Shots section shooter {i} has a zero shot interval"));
    }
    if c.reload_ticks == 0 {
        return Err(format!("Shots section shooter {i} has a zero reload time"));
    }
    check_field("condition_shot_dec", c.condition_shot_dec, 0.0, 1.0)?;
    check_field(
        "condition_queue_shot_dec",
        c.condition_queue_shot_dec,
        0.0,
        1.0,
    )?;
    check_field(
        "fire_dispersion_condition_factor",
        c.fire_dispersion_condition_factor,
        0.0,
        1.0e6,
    )?;
    check_field(
        "damage_condition_factor",
        c.damage_condition_factor,
        0.0,
        1.0,
    )?;
    check_field(
        "misfire_start_condition",
        c.misfire_start_condition,
        0.0,
        1.0,
    )?;
    check_field(
        "misfire_start_prob",
        c.misfire_start_prob,
        0.0,
        SHOT_MISFIRE_MAX_PROB,
    )?;
    check_field("misfire_end_condition", c.misfire_end_condition, 0.0, 1.0)?;
    check_field(
        "misfire_end_prob",
        c.misfire_end_prob,
        0.0,
        SHOT_MISFIRE_MAX_PROB,
    )?;
    if c.misfire_end_condition > c.misfire_start_condition {
        return Err(format!(
            "Shots section shooter {i} misfire end condition {} exceeds the start condition {}",
            c.misfire_end_condition, c.misfire_start_condition
        ));
    }
    check_field("condition_repair_cap", c.condition_repair_cap, 0.0, 1.0)?;
    if c.tri_state_reload
        && (c.reload_start_ticks == 0 || c.reload_mid_ticks == 0 || c.reload_end_ticks == 0)
    {
        return Err(format!(
            "Shots section shooter {i} has a zero tri-state reload stage ({}/{}/{})",
            c.reload_start_ticks, c.reload_mid_ticks, c.reload_end_ticks
        ));
    }
    if !s.condition.is_finite() || !(0.0..=1.0).contains(&s.condition) {
        return Err(format!(
            "Shots section shooter {i} condition {} is out of range 0..=1",
            s.condition
        ));
    }
    if s.hits > s.shots {
        return Err(format!(
            "Shots section shooter {i} hits {} exceed shots {}",
            s.hits, s.shots
        ));
    }
    if let Some(tick) = ctx.tick {
        if s.last_shot_tick > tick {
            return Err(format!(
                "Shots section shooter {i} last_shot_tick {} exceeds the snapshot tick {tick}",
                s.last_shot_tick
            ));
        }
    }
    // Fire cooldown reachability: every shot and every misfire writes
    // `next_fire_tick = tick + interval_ticks.max(1)`, a fresh shooter has 0.
    if s.next_fire_tick != 0 {
        let expected = s
            .last_shot_tick
            .checked_add(c.interval_ticks.max(1))
            .filter(|&t| t != NO_TICK)
            .ok_or_else(|| {
                format!(
                    "Shots section shooter {i} next_fire_tick {} is not reachable from last_shot_tick {} at interval {} (tick arithmetic overflows)",
                    s.next_fire_tick, s.last_shot_tick, c.interval_ticks
                )
            })?;
        if s.next_fire_tick != expected {
            return Err(format!(
                "Shots section shooter {i} next_fire_tick {} is not reachable from last_shot_tick {} at interval {} (expected {expected})",
                s.next_fire_tick, s.last_shot_tick, c.interval_ticks
            ));
        }
    } else if s.last_shot_tick != 0 {
        return Err(format!(
            "Shots section shooter {i} has next_fire_tick 0 after last_shot_tick {}",
            s.last_shot_tick
        ));
    }
    // ---- reload state machine combinations ------------------------------
    let reloading_now = s.reload_end_tick != NO_TICK;
    if reloading_now != (s.reload_stage != ShotReloadStage::None) {
        return Err(format!(
            "Shots section shooter {i} reload state is inconsistent (end tick {}, stage {:?})",
            s.reload_end_tick, s.reload_stage
        ));
    }
    if !reloading_now {
        if s.reload_stage_end_tick != 0 || s.reload_rounds_left != 0 || s.reload_clear_jam {
            return Err(format!(
                "Shots section shooter {i} reload state is inconsistent (end tick {}, stage end {}, {} rounds left, clear jam {})",
                s.reload_end_tick, s.reload_stage_end_tick, s.reload_rounds_left, s.reload_clear_jam
            ));
        }
        return Ok(());
    }
    if s.reload_stage_end_tick > s.reload_end_tick {
        return Err(format!(
            "Shots section shooter {i} reload stage ends at {} after the reload end {}",
            s.reload_stage_end_tick, s.reload_end_tick
        ));
    }
    if let Some(tick) = ctx.tick {
        // Plan 72 S2: the reload completes at the start of the tick equal to
        // its deadline, so `end == tick` is a valid state between two ticks;
        // only a deadline that already passed is stale.
        if s.reload_end_tick < tick {
            return Err(format!(
                "Shots section shooter {i} reload ends at tick {}, before the snapshot tick {tick}",
                s.reload_end_tick
            ));
        }
        if s.reload_stage_end_tick < tick {
            return Err(format!(
                "Shots section shooter {i} reload stage ends at tick {}, before the snapshot tick {tick}",
                s.reload_stage_end_tick
            ));
        }
    }
    if s.reload_clear_jam {
        // A jam-clearing reload (`eUnMisfire`) uses the single timer, moves
        // no ammo and ends with the jam still set.
        if s.reload_stage != ShotReloadStage::Mid
            || s.reload_rounds_left != 0
            || !s.misfire
            || s.reload_end_tick != s.reload_stage_end_tick
        {
            return Err(format!(
                "Shots section shooter {i} jam-clearing reload is inconsistent (stage {:?}, end tick {}, stage end {}, {} rounds left, jam {})",
                s.reload_stage,
                s.reload_end_tick,
                s.reload_stage_end_tick,
                s.reload_rounds_left,
                s.misfire
            ));
        }
    } else if c.tri_state_reload {
        // `Start` -> `Mid` per round -> `End`: both deadlines are exact
        // functions of the stage end, the remaining rounds and the config.
        let mid = c.reload_mid_ticks.max(1);
        let end_ticks = c.reload_end_ticks.max(1);
        let unreachable = |why: &str| {
            format!(
                "Shots section shooter {i} reload deadline {} is not reachable from stage {:?} ending at {} with {} round(s) left ({why})",
                s.reload_end_tick, s.reload_stage, s.reload_stage_end_tick, s.reload_rounds_left
            )
        };
        let expected = match s.reload_stage {
            ShotReloadStage::Start => {
                if s.reload_rounds_left == 0 || s.magazine >= c.magazine_cap || s.reserve == 0 {
                    return Err(format!(
                        "Shots section shooter {i} tri-state Start stage is inconsistent ({} round(s) left, magazine {}/{}, reserve {})",
                        s.reload_rounds_left, s.magazine, c.magazine_cap, s.reserve
                    ));
                }
                mid.checked_mul(u64::from(s.reload_rounds_left))
                    .and_then(|feed| s.reload_stage_end_tick.checked_add(feed))
                    .and_then(|end| end.checked_add(end_ticks))
                    .ok_or_else(|| unreachable("tick arithmetic overflows"))?
            }
            ShotReloadStage::Mid => {
                if s.reload_rounds_left == 0 || s.magazine >= c.magazine_cap || s.reserve == 0 {
                    return Err(format!(
                        "Shots section shooter {i} tri-state Mid stage is inconsistent ({} round(s) left, magazine {}/{}, reserve {})",
                        s.reload_rounds_left, s.magazine, c.magazine_cap, s.reserve
                    ));
                }
                mid.checked_mul(u64::from(s.reload_rounds_left - 1))
                    .and_then(|feed| s.reload_stage_end_tick.checked_add(feed))
                    .and_then(|end| end.checked_add(end_ticks))
                    .ok_or_else(|| unreachable("tick arithmetic overflows"))?
            }
            ShotReloadStage::End => s.reload_stage_end_tick,
            ShotReloadStage::None => {
                return Err(format!(
                    "Shots section shooter {i} reload state is inconsistent (end tick {}, stage {:?})",
                    s.reload_end_tick, s.reload_stage
                ))
            }
        };
        if expected == NO_TICK || s.reload_end_tick != expected {
            return Err(unreachable("expected the stage schedule"));
        }
    } else {
        // Legacy single-timer reload: one deadline serves as the stage end.
        if s.reload_stage != ShotReloadStage::Mid
            || s.reload_end_tick != s.reload_stage_end_tick
        {
            return Err(format!(
                "Shots section shooter {i} legacy reload is inconsistent (stage {:?}, end tick {}, stage end {})",
                s.reload_stage, s.reload_end_tick, s.reload_stage_end_tick
            ));
        }
    }
    Ok(())
}

/// Validates the shot statistics (moved into the shared validator by plan 72
/// S4 so registration, encode and decode agree).
fn validate_shot_stats(stats: &ShotStats) -> Result<(), String> {
    if !stats.condition_restored.is_finite() {
        return Err("Shots state condition_restored is not finite".to_owned());
    }
    if !stats.damage_total.is_finite() || stats.damage_total < 0.0 {
        return Err(format!(
            "Shots state damage_total {} is invalid",
            stats.damage_total
        ));
    }
    if stats.hits > stats.shots {
        return Err(format!(
            "Shots state stats hits {} exceed shots {}",
            stats.hits, stats.shots
        ));
    }
    if (stats.hits == 0 && stats.damage_total != 0.0)
        || (stats.hits > 0 && stats.damage_total <= 0.0)
    {
        return Err(format!(
            "Shots state damage_total {} does not match {} hit(s)",
            stats.damage_total, stats.hits
        ));
    }
    Ok(())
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
