//! `WorldSim` integration of the Shot/Bullet Manager: public API, tick phase,
//! hitscan + damage resolution and the optional `Shots` snapshot section.

use std::time::Instant;

use gwe_world::snapshot::{Reader, SnapshotError, Writer};

use super::*;
use crate::sim::combat::COMBAT_EYE_HEIGHT;

/// Result of one shot damage application.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ShotDamageOutcome {
    /// Health before the hit.
    pub hp_before: f32,
    /// Health after the hit.
    pub hp_after: f32,
    /// The hit killed the agent.
    pub killed: bool,
}

// FLT1 separates agent slots from registered shooter slots.
const NPC_OWNER: u32 = 1 << 31;

#[derive(Clone, Copy)]
pub(super) struct Flight {
    pub(super) bullet_id: u64,
    pub(super) shooter: u32,
    pub(super) seed: u32,
    pub(super) origin: Vec3,
    pub(super) direction: Vec3,
    pub(super) damage: f32,
    pub(super) range: f32,
    pub(super) traveled: f32,
}

impl WorldSim {
    /// Set linear projectile speed in m/s for registered shooters. Zero selects
    /// legacy hitscan. Changing speed mid-flight would alter an accepted shot.
    pub fn set_shot_speed(&mut self, speed: u32) -> bool {
        if speed > 5000 || !self.shots.flights.is_empty() {
            return false;
        }
        self.shots.flight_speed = speed;
        self.shots.dirty = true;
        true
    }

    pub(crate) fn combat_flight_available(&self) -> bool {
        self.shots.flight_speed == 0 || self.shots.flights.len() < SHOT_BULLET_POOL
    }

    pub(crate) fn defer_combat_shot(&mut self, tick:u64, actor:u32, origin:[f32;3], mut direction:[f32;3],
        seed:u32, ammo:u32, range:f32, damage:f32, aimed:bool) -> bool {
        if self.shots.flight_speed == 0 {return false;}
        // Preserve the single combat RNG draw. A miss is deflected and can
        // still strike another body or scenery on the actual trajectory.
        if !aimed {
            let sign=if seed & 1 == 0 {1.0} else {-1.0};
            let [x,y,z]=direction;
            direction=[0.8*x+sign*0.6*z,y,0.8*z-sign*0.6*x];
        }
        let bullet_id=self.shots.take_bullet_id().expect("combat checked id capacity");
        self.shots.push_event(ShotEvent::ShotFired {
            bullet:bullet_id, tick, shooter:actor, actor:Some(actor), origin,direction,seed,ammo,
        });
        self.shots.flights.push(Flight {
            bullet_id, shooter:actor|NPC_OWNER, seed, origin:Vec3::from_array(origin),
            direction:Vec3::from_array(direction), damage,range,traveled:0.,
        });
        true
    }

    // ---- public shot-manager API -------------------------------------------

    /// Shot/bullet manager state, bullet pool, events and statistics.
    #[inline]
    pub fn shots(&self) -> &ShotManager {
        &self.shots
    }

    /// Registers a shooter with the default weapon; returns its slot
    /// (`u32::MAX` when the registration is refused, see
    /// [`Self::try_add_shooter`]).
    pub fn add_shooter(&mut self, id: u64, peer: u32, actor: Option<usize>, seed: u64) -> u32 {
        self.try_add_shooter(id, peer, actor, seed).unwrap_or_else(|_| {
            self.shots.stats.rejected += 1;
            u32::MAX
        })
    }

    /// Registers a shooter with an explicit weapon config; returns its slot
    /// (`u32::MAX` when the registration is refused).
    pub fn add_shooter_with(
        &mut self,
        id: u64,
        peer: u32,
        actor: Option<usize>,
        seed: u64,
        config: ShotWeaponConfig,
    ) -> u32 {
        match self.try_add_shooter_with(id, peer, actor, seed, config) {
            Ok(slot) => slot,
            Err(_) => {
                self.shots.stats.rejected += 1;
                u32::MAX
            }
        }
    }

    /// Plan 72 S4: registers a shooter with the default weapon through the
    /// shared invariant validator, with the world's tick and agent count as
    /// context (the owner actor index is checked against the live agents).
    /// The table-full case, a duplicate id, an out-of-range owner actor and
    /// an invalid weapon config are separate errors; nothing is mutated on
    /// refusal.
    pub fn try_add_shooter(
        &mut self,
        id: u64,
        peer: u32,
        actor: Option<usize>,
        seed: u64,
    ) -> Result<u32, ShotRegisterError> {
        let config = self.shots.default_config;
        self.try_add_shooter_with(id, peer, actor, seed, config)
    }

    /// Plan 72 S4: registers a shooter with an explicit weapon config on the
    /// live world (see [`Self::try_add_shooter`]).
    pub fn try_add_shooter_with(
        &mut self,
        id: u64,
        peer: u32,
        actor: Option<usize>,
        seed: u64,
        config: ShotWeaponConfig,
    ) -> Result<u32, ShotRegisterError> {
        if let Some(slot) = actor.filter(|&slot| self.agent_removed(slot)) {
            return Err(ShotRegisterError::UnknownActor(slot as u32));
        }
        let ctx = ShotInvariantContext {
            tick: Some(self.tick),
            agents: Some(self.agents.len()),
        };
        self.shots.try_register(id, peer, actor, seed, config, ctx)
    }

    /// Queues a shot command for the next tick; `false` when the queue is full.
    pub fn queue_shot(&mut self, cmd: ShotCommand) -> bool {
        if cmd.target.is_some_and(|id| self.agent_removed(id as usize)) {
            self.shots.stats.rejected += 1;
            return false;
        }
        self.shots.queue_command(cmd, self.tick)
    }

    /// Queues a fire command with an explicit origin/direction.
    pub fn queue_fire(&mut self, shooter: u32, origin: [f32; 3], direction: [f32; 3]) -> bool {
        self.queue_shot(ShotCommand::fire(shooter, origin, direction))
    }

    /// Queues a fire command aimed at agent `target`'s eye.
    pub fn queue_fire_at(&mut self, shooter: u32, origin: [f32; 3], target: u32) -> bool {
        self.queue_shot(ShotCommand::fire_at(shooter, origin, target))
    }

    /// Queues a reload command.
    pub fn queue_reload(&mut self, shooter: u32) -> bool {
        self.queue_shot(ShotCommand::reload(shooter))
    }

    /// Queues a reload-cancel command (weapon switch/holster): aborts a running
    /// reload; rounds already fed by a tri-state reload stay in the magazine.
    pub fn queue_cancel_reload(&mut self, shooter: u32) -> bool {
        self.queue_shot(ShotCommand::cancel_reload(shooter))
    }

    /// Sets the weapon condition of a shooter (xray `SetCondition`), clamped to
    /// `0..=1` and to the repair cap of `ShotRepairType::Limited`; returns the
    /// stored condition.
    pub fn set_weapon_condition(
        &mut self,
        shooter: u32,
        condition: f32,
    ) -> Result<f32, ShotRepairError> {
        self.shots.set_condition(shooter, condition, self.tick)
    }

    /// Repairs the weapon of a shooter to its repair ceiling
    /// (`ShotRepairType::Full` -> `1.0`, `Limited` -> `condition_repair_cap`);
    /// returns the new condition.
    pub fn repair_weapon(&mut self, shooter: u32) -> Result<f32, ShotRepairError> {
        self.shots.repair(shooter, self.tick)
    }

    /// Undrained shot events (in emission order).
    #[inline]
    pub fn flight_segments(&self) -> &[FlightSegment] {
        &self.shots.flight_segments
    }

    pub fn shot_events(&self) -> &[ShotEvent] {
        self.shots.events()
    }

    /// Moves all undrained shot events into `out` (keeps the queue capacity).
    pub fn drain_shot_events_into(&mut self, out: &mut Vec<ShotEvent>) {
        out.append(&mut self.shots.events);
    }

    /// Drops all undrained shot events (keeps the allocation).
    pub fn clear_shot_events(&mut self) {
        self.shots.clear_events();
    }

    /// Shot-manager diagnostics snapshot.
    pub fn shot_summary(&self) -> ShotSummary {
        self.shots.summary()
    }

    /// A shooter has its own durable identity. Detach the disappearing
    /// body and retire already queued work for either end of the shot.
    pub(crate) fn forget_shot_agent(&mut self, slot: usize) {
        let id = slot as u32;
        let shots = &mut self.shots;
        shots.flights.retain(|f| f.shooter != (NPC_OWNER | id));
        let before = shots.commands.len();
        shots.commands.retain(|cmd| {
            cmd.target != Some(id)
                && shots.shooters.get(cmd.shooter as usize).is_none_or(|s| s.actor != id)
        });
        shots.stats.rejected += (before - shots.commands.len()) as u64;
        for shooter in &mut shots.shooters {
            if shooter.actor == id {
                shooter.actor = NO_ACTOR;
            }
        }
        shots.events.retain(|event| match event {
            ShotEvent::Damage { target, .. } => *target != id,
            ShotEvent::BulletImpact { target, .. } => *target != Some(id),
            ShotEvent::ShotFired { actor, .. } | ShotEvent::DryFire { actor, .. }
            | ShotEvent::Misfire { actor, .. } | ShotEvent::Jammed { actor, .. } => *actor != Some(id),
            _ => true,
        });
        for bullet in &mut shots.bullets {
            if bullet.target == Some(id) {
                bullet.target = None;
            }
        }
    }

    // ---- tick phase ---------------------------------------------------------

    /// Shot phase of the world tick: completes due reloads, then processes the
    /// queued commands in FIFO order (hitscan + damage + events + bullet pool).
    /// Called from [`WorldSim::tick`] only while [`ShotManager::active`].
    pub(crate) fn shots_phase(&mut self, tick: u64, counters: &mut TickCounters) {
        let start = Instant::now();
        self.shots.advance_reloads(tick);
        let mut flights = std::mem::take(&mut self.shots.flights);
        flights.retain_mut(|f| self.advance_flight(f, tick, counters));
        self.shots.flights = flights;
        if !self.shots.commands.is_empty() {
            let mut cmds = std::mem::take(&mut self.shots.commands);
            for k in 0..cmds.len() {
                let cmd = cmds[k];
                self.shots.stats.processed += 1;
                match cmd.kind {
                    ShotCommandKind::Reload => {
                        self.shots.resolve_reload(cmd.shooter, tick);
                    }
                    ShotCommandKind::CancelReload => {
                        self.shots.resolve_cancel_reload(cmd.shooter, tick);
                    }
                    ShotCommandKind::Fire => self.process_fire_command(cmd, tick, counters),
                }
            }
            cmds.clear();
            self.shots.commands = cmds;
        }
        self.shots.stats.phase_ticks += 1;
        self.shots.stats.phase_ns_sum += start.elapsed().as_nanos() as u64;
    }

    /// Resolves one fire command: aim hint, spread, hitscan, damage, events.
    fn process_fire_command(&mut self, cmd: ShotCommand, tick: u64, counters: &mut TickCounters) {
        let origin = Vec3::from_array(cmd.origin);
        let mut dir = Vec3::from_array(cmd.direction);
        if dir.length_squared() <= 1e-12 {
            // `fire_at`: aim at the target's eye (same eye height as combat LOS).
            if let Some(t) = cmd.target {
                let ti = t as usize;
                if ti < self.agents.len() {
                    let p = self.combat_ecs_pos(ti);
                    let eye = Vec3::new(p.x, p.y + COMBAT_EYE_HEIGHT, p.z);
                    dir = eye - origin;
                }
            }
        }
        if self.shots.flights.len() >= SHOT_BULLET_POOL {
            self.shots.reject(cmd.shooter, ShotReject::QueueFull, tick);
            return;
        }
        let decision = self.shots.resolve_fire(cmd.shooter, origin, dir, tick);
        let FireDecision::Fire {
            bullet_id,
            direction,
            seed,
            damage,
            range,
            ..
        } = decision
        else {
            return;
        };
        counters.shots += 1;
        let mut flight = Flight {
            bullet_id, shooter: cmd.shooter, seed, origin, direction, damage, range, traveled: 0.,
        };
        if self.advance_flight(&mut flight, tick, counters) {
            self.shots.flights.push(flight);
        }
    }

    fn advance_flight(&mut self, f: &mut Flight, tick: u64, counters: &mut TickCounters) -> bool {
        let Flight { bullet_id, shooter, seed, origin, direction, damage, range, traveled } = *f;
        let npc = shooter & NPC_OWNER != 0;
        let shooter = shooter & !NPC_OWNER;
        let shooter_actor = if npc {Some(shooter as usize)} else {
            self.shots.shooters.get(shooter as usize)
                .map(|s| s.actor as usize).filter(|&a| a < self.agents.len())
        };
        let remaining = range - traveled;
        let step = if self.shots.flight_speed == 0 { remaining } else {
            remaining.min(self.shots.flight_speed as f32 / self.hz.max(1) as f32)
        };
        let exclude = shooter_actor
            .filter(|&a| a < self.agents.len())
            .map(|a| self.agents[a].character);
        let from = origin + direction * traveled;
        let hit = self.physics.cast_ray_excluding(from, direction, step, None, exclude);
        let target_agent = hit.character.and_then(|ch| self.agents.iter().position(|a| a.character == ch));
        if let Some(shooter) = shooter_actor {
            let end = if hit.hit { hit.point } else { from + direction * step };
            self.combat_near_miss(shooter, from, end, target_agent, tick, counters);
        }
        let continues = !hit.hit && step < remaining && traveled + step > traveled && traveled + step < range;
        self.shots.push_flight_segment(FlightSegment {
            bullet: bullet_id,
            tick,
            from: from.to_array(),
            to: (if hit.hit { hit.point } else { from + direction * step }).to_array(),
            source: exclude,
            contact: hit.character,
            continues,
        });
        if continues {
            f.traveled += step;
            return true;
        }
        let (kind, end, target_agent) = if hit.hit {
            match target_agent {
                Some(t) => (BulletKind::ActorHit, hit.point, Some(t)),
                None => (BulletKind::LevelImpact, hit.point, None),
            }
        } else {
            (BulletKind::Miss, origin + direction * range, None)
        };
        // Damage through the existing combat/health path (alive targets only).
        let mut target = target_agent.map(|t| t as u32);
        let mut outcome: Option<(usize, ShotDamageOutcome)> = None;
        if kind == BulletKind::ActorHit {
            if let Some(t) = target_agent {
                if self.agents[t].combat.alive {
                    let head = hit.point.y - self.combat_ecs_pos(t).y > COMBAT_EYE_HEIGHT + 0.12;
                    if let Some(out) =
                        self.apply_shot_damage(shooter_actor, t, damage, tick, counters, (bullet_id, head), origin)
                    {
                        outcome = Some((t, out));
                        if npc {
                            self.combat_projectile_event(shooter, t, out.hp_before - out.hp_after);
                        } else {
                            self.shots.stats.hits += 1;
                            self.shots.stats.damage_total += f64::from(out.hp_before - out.hp_after);
                            if out.killed {
                                self.shots.stats.kills += 1;
                            }
                            if let Some(s) = self.shots.shooters.get_mut(shooter as usize) {
                                s.hits = s.hits.saturating_add(1);
                            }
                        }
                    }
                } else {
                    // Dead body keeps its capsule: the bullet stops, no damage.
                    target = Some(t as u32);
                }
            }
        } else if !npc && kind == BulletKind::LevelImpact {
            self.shots.stats.level_impacts += 1;
        } else if !npc {
            self.shots.stats.misses += 1;
        }
        let applied = outcome.map_or(0.0, |(_, out)| out.hp_before - out.hp_after);
        let record = BulletRecord {
            id: bullet_id,
            tick,
            shooter,
            origin: origin.to_array(),
            end: end.to_array(),
            kind,
            seed,
            target,
            damage: applied,
        };
        self.shots.push_bullet(record);
        self.shots.push_event(ShotEvent::BulletImpact {
            tick,
            normal: hit.hit.then_some(hit.normal.to_array()),
            surface: hit.surface,
            shooter,
            bullet: bullet_id,
            kind,
            point: end.to_array(),
            target,
        });
        if let Some((t, out)) = outcome {
            self.shots.push_event(ShotEvent::Damage {
                tick,
                shooter,
                target: t as u32,
                amount: applied,
                hp_before: out.hp_before,
                hp_after: out.hp_after,
                killed: out.killed,
            });
        }
        false
    }

    /// Applies one shot hit to `target` through the existing health/combat path.
    ///
    /// With `--combat` and a shooter actor the full combat reaction path runs
    /// (`combat_on_damaged`: reveal, panic, squad alert, kill); otherwise the
    /// hit is the minimal authoritative path of `apply_net_damage` (`hp` update,
    /// `last_attacker`, kill). Health logic is never duplicated.
    fn apply_shot_damage(
        &mut self,
        shooter: Option<usize>,
        target: usize,
        amount: f32,
        tick: u64,
        counters: &mut TickCounters,
        firearm: (u64, bool),
        origin: Vec3,
    ) -> Option<ShotDamageOutcome> {
        if target >= self.agents.len() || !self.agents[target].combat.alive {
            return None;
        }
        if !amount.is_finite() || amount <= 0.0 {
            return None;
        }
        let hp_before = self.combat_hp(target);
        let hp_after = self.combat_hp_after_damage(target, hp_before, amount, Some(firearm));
        self.combat_set_hp(target, hp_after);
        counters.hits += 1;
        counters.damage_total += f64::from(hp_before - hp_after);
        let killed = hp_after <= 0.0;
        let shooter = shooter.filter(|&s| s < self.agents.len());
        if self.combat.enabled && shooter.is_some() {
            let s = shooter.unwrap_or(target);
            self.remember_squad_damage(target, s, origin, tick);
            self.combat_on_damaged(s, target, hp_before, hp_after, tick, counters);
        } else {
            self.agents[target].combat.last_damaged_tick = tick;
            self.agents[target].combat.last_attacker = shooter.map(|s| s as u32);
            if killed {
                let killer = shooter.unwrap_or(usize::MAX);
                self.combat_kill(target, killer, counters);
            }
        }
        Some(ShotDamageOutcome {
            hp_before,
            hp_after,
            killed,
        })
    }

    // ---- snapshot section (`Shots`, id 8) -----------------------------------

    /// Encodes the shot state into the optional `Shots` section (payload
    /// version 2); `Ok(None)` while the manager was never used (worlds without
    /// shots keep 7 sections).
    ///
    /// Plan 72 S4: the live manager runs through the shared invariant
    /// validator before anything is serialised, so the writer refuses exactly
    /// the states the reader (and registration) refuse.
    pub(crate) fn encode_shots_section(&self) -> Result<Option<Vec<u8>>, String> {
        if !self.shots.dirty {
            return Ok(None);
        }
        let ctx = ShotInvariantContext {
            tick: Some(self.tick),
            agents: Some(self.agents.len()),
        };
        self.shots.validate_invariants(&ctx)?;
        Ok(Some(self.encode_shots_payload()))
    }

    /// Plan 72 S4: the test-only encoder used to craft invalid `Shots`
    /// payloads for the reader tests (the writer refuses those states, the
    /// reader must still reject them).
    #[cfg(test)]
    pub(crate) fn encode_shots_section_unchecked(&self) -> Option<Vec<u8>> {
        if !self.shots.dirty {
            return None;
        }
        Some(self.encode_shots_payload())
    }

    /// Serialises the `Shots` payload without validating it.
    fn encode_shots_payload(&self) -> Vec<u8> {
        let n = self.shots.shooters.len();
        let mut w = Writer::with_capacity(96 + n * 192);
        w.u32(SHOTS_SECTION_VERSION);
        w.u32(self.hz);
        w.u32(n as u32);
        for s in &self.shots.shooters {
            w.u64(s.id);
            w.u32(s.peer);
            w.u32(s.actor);
            w.u32(s.magazine);
            w.u32(s.reserve);
            w.f32(s.config.damage);
            w.f32(s.config.range);
            w.u64(s.config.interval_ticks);
            w.u64(s.config.reload_ticks);
            w.f32(s.config.spread_deg);
            w.f32(s.config.recoil_step_deg);
            w.f32(s.config.recoil_max_deg);
            w.u32(s.config.magazine_cap);
            w.u32(s.config.reserve_cap);
            w.u64(s.rng);
            w.u64(s.next_fire_tick);
            w.u64(s.reload_end_tick);
            w.f32(s.recoil_deg);
            w.u64(s.last_shot_tick);
            w.u32(s.shots);
            w.u32(s.hits);
            // Version 2 extension: wear, misfire, reload stages and their config.
            w.f32(s.condition);
            w.bool(s.misfire);
            w.u32(s.misfires);
            w.u8(s.reload_stage.to_u8());
            w.u64(s.reload_stage_end_tick);
            w.u32(s.reload_rounds_left);
            w.bool(s.reload_clear_jam);
            w.f32(s.config.condition_shot_dec);
            w.f32(s.config.condition_queue_shot_dec);
            w.f32(s.config.fire_dispersion_condition_factor);
            w.f32(s.config.damage_condition_factor);
            w.f32(s.config.misfire_start_condition);
            w.f32(s.config.misfire_start_prob);
            w.f32(s.config.misfire_end_condition);
            w.f32(s.config.misfire_end_prob);
            w.bool(s.config.use_condition);
            w.u8(s.config.repair_type.to_u8());
            w.f32(s.config.condition_repair_cap);
            w.bool(s.config.tri_state_reload);
            w.u64(s.config.reload_start_ticks);
            w.u64(s.config.reload_mid_ticks);
            w.u64(s.config.reload_end_ticks);
        }
        w.u64(self.shots.next_bullet_id);
        let st = &self.shots.stats;
        w.u64(st.commands);
        w.u64(st.processed);
        w.u64(st.shots);
        w.u64(st.hits);
        w.u64(st.misses);
        w.u64(st.level_impacts);
        w.f64(st.damage_total);
        w.u64(st.kills);
        w.u64(st.dry_fires);
        w.u64(st.reloads_started);
        w.u64(st.reloads_done);
        w.u64(st.rejected);
        w.u64(st.cooldown_rejects);
        w.u64(st.bullets_evicted);
        w.u64(st.events_dropped);
        w.u64(st.queue_dropped);
        w.u64(st.phase_ticks);
        w.u64(st.phase_ns_sum);
        // Version 2 extension: wear/misfire/repair counters.
        w.u64(st.misfires);
        w.u64(st.jam_clicks);
        w.u64(st.jams_cleared);
        w.u64(st.reloads_cancelled);
        w.u64(st.reload_stages);
        w.u64(st.repairs);
        w.f32(st.condition_restored);
        if self.shots.flight_speed != 0 {
            w.u32(u32::from_le_bytes(*b"FLT1"));
            w.u32(self.shots.flight_speed);
            w.u32(self.shots.flights.len() as u32);
            for f in &self.shots.flights {
                w.u64(f.bullet_id);
                w.u32(f.shooter);
                w.u32(f.seed);
                for v in [f.origin, f.direction] {
                    for x in v.to_array() { w.f32(x); }
                }
                w.f32(f.damage);
                w.f32(f.range);
                w.f32(f.traveled);
            }
        }
        w.finish()
    }

    /// Decodes the optional `Shots` section into an owned manager without
    /// touching the live world (plan 67, T2): the commit phase swaps the
    /// manager in only after every section validated, so a late failure keeps
    /// the queue of shot commands, the undrained events, the bullet ring and
    /// the per-shooter RNG of the receiving world. A snapshot without the
    /// section yields the fresh empty manager.
    ///
    /// Plan 67 T3: every ballistic, wear and timer field of the saved weapon
    /// description is checked for finiteness and range, and cross-checked
    /// against the saved shooter state (`recoil_deg <= recoil_max_deg`,
    /// `hits <= shots`, pending reload timers not before `tick`, unique
    /// shooter ids). `tick` is the snapshot tick the section was taken at.
    ///
    /// Plan 72 S2/S4: the checks run through the shared
    /// [`validate_shot_invariants`] (the same function registration and the
    /// snapshot writer use). A reload whose deadline equals the snapshot tick
    /// is legal — it completes at the start of that tick — and restoring never
    /// completes anything by itself: the restored manager emits no event and
    /// the reload finishes exactly once on the next tick.
    pub(crate) fn decode_shots_section(
        &self,
        data: Option<&[u8]>,
        tick: u64,
    ) -> Result<ShotManager, String> {
        let Some(data) = data else {
            return Ok(ShotManager::new(self.hz));
        };
        let mut r = Reader::new(data);
        let err = |e: SnapshotError| format!("cannot restore shot state: {e}");
        let version = r.u32().map_err(err)?;
        if version != 1 && version != SHOTS_SECTION_VERSION {
            return Err(format!(
                "cannot restore shot state: unsupported Shots section version {version} (expected 1 or {SHOTS_SECTION_VERSION})"
            ));
        }
        let legacy = version == 1;
        let defaults = ShotWeaponConfig::new(self.hz);
        let hz = r.u32().map_err(err)?;
        if hz != self.hz {
            return Err(format!(
                "snapshot shots mismatch: snapshot hz {hz}, world hz {}",
                self.hz
            ));
        }
        let count = r.u32().map_err(err)? as usize;
        if count > SHOT_MAX_SHOOTERS {
            return Err(format!(
                "Shots section holds {count} shooters (limit {SHOT_MAX_SHOOTERS})"
            ));
        }
        let mut shooters = Vec::with_capacity(count);
        let mut reloading = 0usize;
        for i in 0..count {
            let id = r.u64().map_err(err)?;
            let peer = r.u32().map_err(err)?;
            let actor = r.u32().map_err(err)?;
            let magazine = r.u32().map_err(err)?;
            let reserve = r.u32().map_err(err)?;
            let damage = r.f32().map_err(err)?;
            let range = r.f32().map_err(err)?;
            let interval_ticks = r.u64().map_err(err)?;
            let reload_ticks = r.u64().map_err(err)?;
            let spread_deg = r.f32().map_err(err)?;
            let recoil_step_deg = r.f32().map_err(err)?;
            let recoil_max_deg = r.f32().map_err(err)?;
            let magazine_cap = r.u32().map_err(err)?;
            let reserve_cap = r.u32().map_err(err)?;
            let rng = r.u64().map_err(err)?;
            let next_fire_tick = r.u64().map_err(err)?;
            let reload_end_tick = r.u64().map_err(err)?;
            let recoil_deg = r.f32().map_err(err)?;
            let last_shot_tick = r.u64().map_err(err)?;
            let shots = r.u32().map_err(err)?;
            let hits = r.u32().map_err(err)?;
            // Version 2 extension (version 1 payloads get the defaults).
            let mut condition = 1.0f32;
            let mut misfire = false;
            let mut misfires = 0u32;
            let mut reload_stage = if reload_end_tick != NO_TICK {
                ShotReloadStage::Mid
            } else {
                ShotReloadStage::None
            };
            let mut reload_stage_end_tick = if reload_end_tick != NO_TICK {
                reload_end_tick
            } else {
                0
            };
            let mut reload_rounds_left = 0u32;
            let mut reload_clear_jam = false;
            let mut condition_shot_dec = defaults.condition_shot_dec;
            let mut condition_queue_shot_dec = defaults.condition_queue_shot_dec;
            let mut fire_dispersion_condition_factor = defaults.fire_dispersion_condition_factor;
            let mut damage_condition_factor = defaults.damage_condition_factor;
            let mut misfire_start_condition = defaults.misfire_start_condition;
            let mut misfire_start_prob = defaults.misfire_start_prob;
            let mut misfire_end_condition = defaults.misfire_end_condition;
            let mut misfire_end_prob = defaults.misfire_end_prob;
            let mut use_condition = defaults.use_condition;
            let mut repair_type = defaults.repair_type;
            let mut condition_repair_cap = defaults.condition_repair_cap;
            let mut tri_state_reload = defaults.tri_state_reload;
            let mut reload_start_ticks = defaults.reload_start_ticks;
            let mut reload_mid_ticks = defaults.reload_mid_ticks;
            let mut reload_end_ticks = defaults.reload_end_ticks;
            if !legacy {
                condition = r.f32().map_err(err)?;
                misfire = r.bool().map_err(err)?;
                misfires = r.u32().map_err(err)?;
                let stage_raw = r.u8().map_err(err)?;
                reload_stage = ShotReloadStage::from_u8(stage_raw).ok_or_else(|| {
                    format!("Shots section shooter {i} has unknown reload stage {stage_raw}")
                })?;
                reload_stage_end_tick = r.u64().map_err(err)?;
                reload_rounds_left = r.u32().map_err(err)?;
                reload_clear_jam = r.bool().map_err(err)?;
                condition_shot_dec = r.f32().map_err(err)?;
                condition_queue_shot_dec = r.f32().map_err(err)?;
                fire_dispersion_condition_factor = r.f32().map_err(err)?;
                damage_condition_factor = r.f32().map_err(err)?;
                misfire_start_condition = r.f32().map_err(err)?;
                misfire_start_prob = r.f32().map_err(err)?;
                misfire_end_condition = r.f32().map_err(err)?;
                misfire_end_prob = r.f32().map_err(err)?;
                use_condition = r.bool().map_err(err)?;
                let repair_raw = r.u8().map_err(err)?;
                repair_type = ShotRepairType::from_u8(repair_raw).ok_or_else(|| {
                    format!("Shots section shooter {i} has unknown repair type {repair_raw}")
                })?;
                condition_repair_cap = r.f32().map_err(err)?;
                tri_state_reload = r.bool().map_err(err)?;
                reload_start_ticks = r.u64().map_err(err)?;
                reload_mid_ticks = r.u64().map_err(err)?;
                reload_end_ticks = r.u64().map_err(err)?;
            }
            if reload_end_tick != NO_TICK {
                reloading += 1;
            }
            shooters.push(Shooter {
                id,
                peer,
                actor,
                magazine,
                reserve,
                config: ShotWeaponConfig {
                    magazine_cap,
                    reserve_cap,
                    damage,
                    range,
                    interval_ticks,
                    reload_ticks,
                    spread_deg,
                    recoil_step_deg,
                    recoil_max_deg,
                    condition_shot_dec,
                    condition_queue_shot_dec,
                    fire_dispersion_condition_factor,
                    damage_condition_factor,
                    misfire_start_condition,
                    misfire_start_prob,
                    misfire_end_condition,
                    misfire_end_prob,
                    use_condition,
                    repair_type,
                    condition_repair_cap,
                    tri_state_reload,
                    reload_start_ticks,
                    reload_mid_ticks,
                    reload_end_ticks,
                },
                rng,
                next_fire_tick,
                reload_end_tick,
                condition,
                misfire,
                misfires,
                reload_stage,
                reload_stage_end_tick,
                reload_rounds_left,
                reload_clear_jam,
                recoil_deg,
                last_shot_tick,
                shots,
                hits,
            });
        }
        let next_bullet_id = r.u64().map_err(err)?;
        let mut stats = ShotStats::default();
        stats.commands = r.u64().map_err(err)?;
        stats.processed = r.u64().map_err(err)?;
        stats.shots = r.u64().map_err(err)?;
        stats.hits = r.u64().map_err(err)?;
        stats.misses = r.u64().map_err(err)?;
        stats.level_impacts = r.u64().map_err(err)?;
        stats.damage_total = r.f64().map_err(err)?;
        stats.kills = r.u64().map_err(err)?;
        stats.dry_fires = r.u64().map_err(err)?;
        stats.reloads_started = r.u64().map_err(err)?;
        stats.reloads_done = r.u64().map_err(err)?;
        stats.rejected = r.u64().map_err(err)?;
        stats.cooldown_rejects = r.u64().map_err(err)?;
        stats.bullets_evicted = r.u64().map_err(err)?;
        stats.events_dropped = r.u64().map_err(err)?;
        stats.queue_dropped = r.u64().map_err(err)?;
        stats.phase_ticks = r.u64().map_err(err)?;
        stats.phase_ns_sum = r.u64().map_err(err)?;
        if !legacy {
            stats.misfires = r.u64().map_err(err)?;
            stats.jam_clicks = r.u64().map_err(err)?;
            stats.jams_cleared = r.u64().map_err(err)?;
            stats.reloads_cancelled = r.u64().map_err(err)?;
            stats.reload_stages = r.u64().map_err(err)?;
            stats.repairs = r.u64().map_err(err)?;
            stats.condition_restored = r.f32().map_err(err)?;
        }
        let mut manager = ShotManager::new(self.hz);
        if !r.is_empty() {
            if r.u32().map_err(err)? != u32::from_le_bytes(*b"FLT1") {
                return Err("invalid projectile extension".into());
            }
            manager.flight_speed = r.u32().map_err(err)?;
            let count = r.u32().map_err(err)? as usize;
            if !(1..=5000).contains(&manager.flight_speed) || count > SHOT_BULLET_POOL {
                return Err("invalid projectile limits".into());
            }
            let mut last = 0;
            for _ in 0..count {
                let bullet_id = r.u64().map_err(err)?;
                let shooter = r.u32().map_err(err)?;
                let seed = r.u32().map_err(err)?;
                let origin = Vec3::new(r.f32().map_err(err)?,r.f32().map_err(err)?,r.f32().map_err(err)?);
                let direction = Vec3::new(r.f32().map_err(err)?,r.f32().map_err(err)?,r.f32().map_err(err)?);
                let damage = r.f32().map_err(err)?;
                let range = r.f32().map_err(err)?;
                let traveled = r.f32().map_err(err)?;
                let invalid_owner = if shooter & NPC_OWNER != 0 {
                    (shooter & !NPC_OWNER) as usize >= self.agents.len()
                } else { shooter as usize >= shooters.len() };
                if bullet_id <= last || bullet_id >= next_bullet_id || invalid_owner
                    || !origin.is_finite() || !direction.is_finite() || (direction.length_squared() - 1.).abs() > 0.0001
                    || !damage.is_finite() || damage <= 0. || !range.is_finite()
                    || !(0. < traveled && traveled < range) {
                    return Err("invalid in-flight projectile".into());
                }
                last = bullet_id;
                manager.flights.push(Flight { bullet_id, shooter, seed, origin, direction, damage, range, traveled });
            }
        }
        if !r.is_empty() {
            return Err(format!(
                "cannot restore shot state: Shots section has {} trailing bytes",
                r.remaining()
            ));
        }
        manager.shooters = shooters;
        manager.reloading = reloading;
        manager.next_bullet_id = next_bullet_id;
        manager.stats = stats;
        manager.dirty = true;
        // Plan 72 S4: every invariant of the restored manager runs through
        // the shared validator before it can be committed; a refusal leaves
        // the live world's manager (commands, events, bullets, RNG) intact
        // because the caller swaps the manager in only on `Ok`.
        let ctx = ShotInvariantContext {
            tick: Some(tick),
            agents: Some(self.agents.len()),
        };
        manager.validate_invariants(&ctx)?;
        Ok(manager)
    }

    /// Applies a decoded `Shots` manager (plan 67, T2): an infallible swap in
    /// the commit phase. The queue of pending shot commands, the undrained
    /// events, the bullet ring and the per-shooter RNG of the previous world
    /// are replaced only here, after every section validated.
    pub(crate) fn apply_shots_manager(&mut self, manager: ShotManager) {
        self.shots = manager;
    }

    /// Restores the `Shots` section directly (decode + swap). A snapshot
    /// without the section resets the manager to the fresh empty state; a
    /// version 1 payload (before wear/misfire/reload stages) loads with
    /// default condition/misfire/repair/reload settings. Used by the direct
    /// section tests; the world loader decodes in the preparation phase and
    /// swaps the manager in the commit phase (plan 67, T2).
    #[cfg(test)]
    pub(crate) fn restore_shots_section(&mut self, data: Option<&[u8]>) -> Result<(), String> {
        let manager = self.decode_shots_section(data, self.tick)?;
        self.apply_shots_manager(manager);
        Ok(())
    }
}
