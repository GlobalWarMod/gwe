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

impl WorldSim {
    // ---- public shot-manager API -------------------------------------------

    /// Shot/bullet manager state, bullet pool, events and statistics.
    #[inline]
    pub fn shots(&self) -> &ShotManager {
        &self.shots
    }

    /// Registers a shooter with the default weapon; returns its slot.
    pub fn add_shooter(&mut self, id: u64, peer: u32, actor: Option<usize>, seed: u64) -> u32 {
        let slot = self.shots.add_shooter(id, peer, actor, seed);
        if slot == u32::MAX {
            self.shots.stats.rejected += 1;
        }
        slot
    }

    /// Registers a shooter with an explicit weapon config; returns its slot.
    pub fn add_shooter_with(
        &mut self,
        id: u64,
        peer: u32,
        actor: Option<usize>,
        seed: u64,
        config: ShotWeaponConfig,
    ) -> u32 {
        let slot = self.shots.add_shooter_with(id, peer, actor, seed, config);
        if slot == u32::MAX {
            self.shots.stats.rejected += 1;
        }
        slot
    }

    /// Queues a shot command for the next tick; `false` when the queue is full.
    pub fn queue_shot(&mut self, cmd: ShotCommand) -> bool {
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

    // ---- tick phase ---------------------------------------------------------

    /// Shot phase of the world tick: completes due reloads, then processes the
    /// queued commands in FIFO order (hitscan + damage + events + bullet pool).
    /// Called from [`WorldSim::tick`] only while [`ShotManager::active`].
    pub(crate) fn shots_phase(&mut self, tick: u64, counters: &mut TickCounters) {
        let start = Instant::now();
        self.shots.advance_reloads(tick);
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
        let decision = self.shots.resolve_fire(cmd.shooter, origin, dir, tick);
        let FireDecision::Fire {
            direction,
            seed,
            damage,
            range,
            shooter_actor,
        } = decision
        else {
            return;
        };
        counters.shots += 1;
        // Hitscan against the level trimesh + character capsules (shooter excluded).
        let exclude = shooter_actor
            .filter(|&a| a < self.agents.len())
            .map(|a| self.agents[a].character);
        let hit = self
            .physics
            .cast_ray_excluding(origin, direction, range, None, exclude);
        let (kind, end, target_agent) = if hit.hit {
            match hit.character {
                Some(ch) => match self.agents.iter().position(|a| a.character == ch) {
                    Some(t) => (BulletKind::ActorHit, hit.point, Some(t)),
                    None => (BulletKind::LevelImpact, hit.point, None),
                },
                None => (BulletKind::LevelImpact, hit.point, None),
            }
        } else {
            (BulletKind::Miss, origin + direction * range, None)
        };
        let bullet_id = self.shots.next_bullet_id;
        self.shots.next_bullet_id += 1;
        // Damage through the existing combat/health path (alive targets only).
        let mut target = target_agent.map(|t| t as u32);
        let mut outcome: Option<(usize, ShotDamageOutcome)> = None;
        if kind == BulletKind::ActorHit {
            if let Some(t) = target_agent {
                if self.agents[t].combat.alive {
                    if let Some(out) =
                        self.apply_shot_damage(shooter_actor, t, damage, tick, counters)
                    {
                        outcome = Some((t, out));
                        self.shots.stats.hits += 1;
                        self.shots.stats.damage_total += f64::from(damage);
                        if out.killed {
                            self.shots.stats.kills += 1;
                        }
                        if let Some(s) = self.shots.shooters.get_mut(cmd.shooter as usize) {
                            s.hits = s.hits.saturating_add(1);
                        }
                    }
                } else {
                    // Dead body keeps its capsule: the bullet stops, no damage.
                    target = Some(t as u32);
                }
            }
        } else if kind == BulletKind::LevelImpact {
            self.shots.stats.level_impacts += 1;
        } else {
            self.shots.stats.misses += 1;
        }
        let applied = outcome.map_or(0.0, |_| damage);
        let record = BulletRecord {
            id: bullet_id,
            tick,
            shooter: cmd.shooter,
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
            shooter: cmd.shooter,
            bullet: bullet_id,
            kind,
            point: end.to_array(),
            target,
        });
        if let Some((t, out)) = outcome {
            self.shots.push_event(ShotEvent::Damage {
                tick,
                shooter: cmd.shooter,
                target: t as u32,
                amount: damage,
                hp_before: out.hp_before,
                hp_after: out.hp_after,
                killed: out.killed,
            });
        }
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
    ) -> Option<ShotDamageOutcome> {
        if target >= self.agents.len() || !self.agents[target].combat.alive {
            return None;
        }
        if !amount.is_finite() || amount <= 0.0 {
            return None;
        }
        let hp_before = self.combat_hp(target);
        let hp_after = (hp_before - amount).max(0.0);
        self.combat_set_hp(target, hp_after);
        counters.hits += 1;
        counters.damage_total += f64::from(amount);
        let killed = hp_after <= 0.0;
        let shooter = shooter.filter(|&s| s < self.agents.len());
        if self.combat.enabled && shooter.is_some() {
            let s = shooter.unwrap_or(target);
            self.combat_on_damaged(s, target, hp_before, hp_after, tick, counters);
        } else {
            self.agents[target].combat.last_damaged_tick = tick;
            self.agents[target].combat.last_attacker = shooter.map(|s| s as u32);
            if killed {
                let killer = shooter.unwrap_or(target);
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
    /// version 2); `None` while the manager was never used (worlds without
    /// shots keep 7 sections).
    pub(crate) fn encode_shots_section(&self) -> Option<Vec<u8>> {
        if !self.shots.dirty {
            return None;
        }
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
        Some(w.finish())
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
    /// `hits <= shots`, pending reload timers after `tick`, unique shooter
    /// ids). `tick` is the snapshot tick the section was taken at.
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
            if actor != NO_ACTOR && actor as usize >= self.agents.len() {
                return Err(format!(
                    "Shots section shooter {i} actor {actor} is out of range ({} agents)",
                    self.agents.len()
                ));
            }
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
            if magazine > magazine_cap {
                return Err(format!(
                    "Shots section shooter {i} has {magazine} rounds (magazine {magazine_cap})"
                ));
            }
            if reserve > reserve_cap {
                return Err(format!(
                    "Shots section shooter {i} has {reserve} reserve rounds (cap {reserve_cap})"
                ));
            }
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
                if !condition.is_finite() || !(0.0..=1.0).contains(&condition) {
                    return Err(format!(
                        "Shots section shooter {i} condition {condition} is out of range 0..=1"
                    ));
                }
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
                if reload_rounds_left > magazine_cap {
                    return Err(format!(
                        "Shots section shooter {i} reloads {reload_rounds_left} rounds (magazine {magazine_cap})"
                    ));
                }
            }
            let reloading_now = reload_end_tick != NO_TICK;
            if reloading_now != (reload_stage != ShotReloadStage::None) {
                return Err(format!(
                    "Shots section shooter {i} reload state is inconsistent (end tick {reload_end_tick}, stage {reload_stage:?})"
                ));
            }
            if reloading_now && reload_stage_end_tick > reload_end_tick {
                return Err(format!(
                    "Shots section shooter {i} reload stage ends at {} after the reload end {reload_end_tick}",
                    reload_stage_end_tick
                ));
            }
            if reloading_now {
                reloading += 1;
            }
            // Plan 67 T3: the saved weapon description and its state must be
            // finite, in the ballistic range and consistent with each other.
            if shooters.iter().any(|s: &Shooter| s.id == id) {
                return Err(format!(
                    "Shots section shooter {i} duplicates shooter id {id}"
                ));
            }
            if magazine_cap == 0 {
                return Err(format!(
                    "Shots section shooter {i} has an empty magazine capacity"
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
            check_field("damage", damage, 0.0, 1.0e6)?;
            if damage <= 0.0 {
                return Err(format!(
                    "Shots section shooter {i} has non-positive damage {damage}"
                ));
            }
            check_field("range", range, 0.0, 1.0e6)?;
            if range <= 0.0 {
                return Err(format!(
                    "Shots section shooter {i} has non-positive range {range}"
                ));
            }
            check_field("spread", spread_deg, 0.0, 180.0)?;
            check_field("recoil step", recoil_step_deg, 0.0, 180.0)?;
            check_field("recoil max", recoil_max_deg, 0.0, 180.0)?;
            check_field("recoil", recoil_deg, 0.0, recoil_max_deg)?;
            if interval_ticks == 0 {
                return Err(format!(
                    "Shots section shooter {i} has a zero shot interval"
                ));
            }
            if reload_ticks == 0 {
                return Err(format!("Shots section shooter {i} has a zero reload time"));
            }
            check_field("condition_shot_dec", condition_shot_dec, 0.0, 1.0)?;
            check_field("condition_queue_shot_dec", condition_queue_shot_dec, 0.0, 1.0)?;
            check_field(
                "fire_dispersion_condition_factor",
                fire_dispersion_condition_factor,
                0.0,
                1.0e6,
            )?;
            check_field("damage_condition_factor", damage_condition_factor, 0.0, 1.0)?;
            check_field("misfire_start_condition", misfire_start_condition, 0.0, 1.0)?;
            check_field("misfire_start_prob", misfire_start_prob, 0.0, SHOT_MISFIRE_MAX_PROB)?;
            check_field("misfire_end_condition", misfire_end_condition, 0.0, 1.0)?;
            check_field("misfire_end_prob", misfire_end_prob, 0.0, SHOT_MISFIRE_MAX_PROB)?;
            if misfire_end_condition > misfire_start_condition {
                return Err(format!(
                    "Shots section shooter {i} misfire end condition {misfire_end_condition} exceeds the start condition {misfire_start_condition}"
                ));
            }
            check_field("condition_repair_cap", condition_repair_cap, 0.0, 1.0)?;
            if tri_state_reload
                && (reload_start_ticks == 0 || reload_mid_ticks == 0 || reload_end_ticks == 0)
            {
                return Err(format!(
                    "Shots section shooter {i} has a zero tri-state reload stage ({reload_start_ticks}/{reload_mid_ticks}/{reload_end_ticks})"
                ));
            }
            if hits > shots {
                return Err(format!(
                    "Shots section shooter {i} hits {hits} exceed shots {shots}"
                ));
            }
            if last_shot_tick > tick {
                return Err(format!(
                    "Shots section shooter {i} last_shot_tick {last_shot_tick} exceeds the snapshot tick {tick}"
                ));
            }
            if reloading_now && reload_end_tick <= tick {
                return Err(format!(
                    "Shots section shooter {i} reload ends at tick {reload_end_tick}, not after the snapshot tick {tick}"
                ));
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
            if !stats.condition_restored.is_finite() {
                return Err(
                    "cannot restore shot state: condition_restored is not finite".to_owned(),
                );
            }
        }
        if !r.is_empty() {
            return Err(format!(
                "cannot restore shot state: Shots section has {} trailing bytes",
                r.remaining()
            ));
        }
        // Plan 67 T3: the shot statistics are finite and consistent.
        if !stats.damage_total.is_finite() || stats.damage_total < 0.0 {
            return Err(format!(
                "cannot restore shot state: damage_total {} is invalid",
                stats.damage_total
            ));
        }
        if stats.hits > stats.shots {
            return Err(format!(
                "cannot restore shot state: stats hits {} exceed shots {}",
                stats.hits, stats.shots
            ));
        }
        if (stats.hits == 0 && stats.damage_total != 0.0)
            || (stats.hits > 0 && stats.damage_total <= 0.0)
        {
            return Err(format!(
                "cannot restore shot state: damage_total {} does not match {} hit(s)",
                stats.damage_total, stats.hits
            ));
        }
        let mut manager = ShotManager::new(self.hz);
        manager.shooters = shooters;
        manager.reloading = reloading;
        manager.next_bullet_id = next_bullet_id;
        manager.stats = stats;
        manager.dirty = true;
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
