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

    /// Encodes the shot state into the optional `Shots` section; `None` while
    /// the manager was never used (worlds without shots keep 7 sections).
    pub(crate) fn encode_shots_section(&self) -> Option<Vec<u8>> {
        if !self.shots.dirty {
            return None;
        }
        let n = self.shots.shooters.len();
        let mut w = Writer::with_capacity(64 + n * 104);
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
        Some(w.finish())
    }

    /// Restores the `Shots` section. A snapshot without the section resets the
    /// manager to the fresh empty state (old `GWESNAP` v2 snapshots still load).
    pub(crate) fn restore_shots_section(&mut self, data: Option<&[u8]>) -> Result<(), String> {
        let Some(data) = data else {
            self.shots = ShotManager::new(self.hz);
            return Ok(());
        };
        let mut r = Reader::new(data);
        let err = |e: SnapshotError| format!("cannot restore shot state: {e}");
        let version = r.u32().map_err(err)?;
        if version != SHOTS_SECTION_VERSION {
            return Err(format!(
                "cannot restore shot state: unsupported Shots section version {version} (expected {SHOTS_SECTION_VERSION})"
            ));
        }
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
                },
                rng,
                next_fire_tick,
                reload_end_tick,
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
        if !r.is_empty() {
            return Err(format!(
                "cannot restore shot state: Shots section has {} trailing bytes",
                r.remaining()
            ));
        }
        self.shots = ShotManager::new(self.hz);
        self.shots.shooters = shooters;
        self.shots.reloading = reloading;
        self.shots.next_bullet_id = next_bullet_id;
        self.shots.stats = stats;
        self.shots.dirty = true;
        Ok(())
    }
}
