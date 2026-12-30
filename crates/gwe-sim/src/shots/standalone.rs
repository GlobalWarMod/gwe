//! Standalone `ShotManager` driver for app-local weapons (`--weapon`).
//!
//! [`ShotManager::step_standalone`] processes the queued commands without a
//! `WorldSim` (the app keeps the shot manager separate from the world
//! simulation, which only exists under `--sim`): the weapon state machines
//! (`resolve_fire`, `resolve_reload`, reload stages, misfire/jam, wear and
//! RNG) are the same ones the world path uses; only the consequences that
//! need agents are omitted.
//!
//! Hitscan mirrors `WorldSim::process_fire_command` as far as the app needs:
//! one `PhysicsWorld::cast_ray_excluding` query from the command origin along
//! the jittered direction up to `range`, the shooter's own capsule excluded
//! (`exclude_character`). Static level geometry is `BulletKind::LevelImpact`;
//! another character capsule (e.g. a simulation agent in a shared world) is
//! reported as `BulletKind::ActorHit` with `target: None` and **deals no
//! damage** (the standalone manager owns no agents); nothing within range is
//! `BulletKind::Miss` ending at `origin + direction * range`. The bullet
//! record pool and the `BulletImpact` events are produced exactly like the
//! world path (`ShotFired`, reload, dry fire, jam and rejection events come
//! from the shared state machines).

use super::*;

impl ShotManager {
    /// Linear flight in metres per second. Zero retains hitscan.
    pub fn set_standalone_speed(&mut self, speed: u32) -> bool {
        if speed > 5000 || !self.flights.is_empty() { return false; }
        self.flight_speed = speed;
        true
    }

    pub fn standalone_speed(&self) -> u32 { self.flight_speed }

    /// Advances running reloads and processes the queued commands in FIFO
    /// order against `physics` (standalone counterpart of the `WorldSim`
    /// shot phase: no agents, no damage, no tick timing counters beyond
    /// `phase_ticks`). Costs nothing while [`ShotManager::active`] is false.
    pub fn step_standalone(
        &mut self,
        physics: &dyn PhysicsWorld,
        tick: u64,
        exclude_character: Option<CharacterId>,
    ) {
        self.flight_segments.clear();
        if !self.active() {
            return;
        }
        let mut flights = std::mem::take(&mut self.flights);
        flights.retain_mut(|f| self.advance_standalone(f, physics, tick, exclude_character));
        self.flights = flights;
        self.advance_reloads(tick);
        if self.commands.is_empty() {
            return;
        }
        let mut cmds = std::mem::take(&mut self.commands);
        for k in 0..cmds.len() {
            let cmd = cmds[k];
            self.stats.processed += 1;
            match cmd.kind {
                ShotCommandKind::Reload => {
                    self.resolve_reload(cmd.shooter, tick);
                }
                ShotCommandKind::CancelReload => {
                    self.resolve_cancel_reload(cmd.shooter, tick);
                }
                ShotCommandKind::Fire => {
                    self.standalone_fire(cmd, physics, tick, exclude_character)
                }
            }
        }
        cmds.clear();
        self.commands = cmds;
        self.stats.phase_ticks += 1;
    }

    /// Resolves one fire command without agents: shared validation/spread/RNG
    /// (`resolve_fire`), one hitscan query against `physics`, one bullet
    /// record and one `BulletImpact` event.
    fn standalone_fire(
        &mut self,
        cmd: ShotCommand,
        physics: &dyn PhysicsWorld,
        tick: u64,
        exclude: Option<CharacterId>,
    ) {
        let origin = Vec3::from_array(cmd.origin);
        let dir = Vec3::from_array(cmd.direction);
        if self.flights.len() >= SHOT_BULLET_POOL {
            self.reject(cmd.shooter, ShotReject::QueueFull, tick);
            return;
        }
        let decision = self.resolve_fire(cmd.shooter, origin, dir, tick);
        let FireDecision::Fire {
            bullet_id,
            direction,
            seed,
            range,
            ..
        } = decision
        else {
            return;
        };
        let mut f = world::Flight { bullet_id, shooter: cmd.shooter, seed, origin, direction,
            damage: 0., range, traveled: 0. };
        if self.advance_standalone(&mut f, physics, tick, exclude) {
            self.flights.push(f);
        }
    }

    fn advance_standalone(&mut self, f: &mut world::Flight, physics: &dyn PhysicsWorld,
        tick: u64, exclude: Option<CharacterId>) -> bool {
        let world::Flight { bullet_id, shooter, seed, origin, direction, range, traveled, .. } = *f;
        let remaining = range - traveled;
        let step = if self.flight_speed == 0 { remaining } else {
            remaining.min(self.flight_speed as f32 / self.hz.max(1) as f32)
        };
        let from = origin + direction * traveled;
        let hit = physics.cast_ray_excluding(from, direction, step, None, exclude);
        let continues = !hit.hit && step < remaining;
        self.push_flight_segment(FlightSegment {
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
        let (kind, end) = if hit.hit {
            let kind = if hit.character.is_some() {
                BulletKind::ActorHit
            } else {
                BulletKind::LevelImpact
            };
            (kind, hit.point)
        } else {
            (BulletKind::Miss, origin + direction * range)
        };
        match kind {
            BulletKind::LevelImpact => self.stats.level_impacts += 1,
            BulletKind::Miss => self.stats.misses += 1,
            // No damage is applied here, so `hits` stays 0 (no agents).
            BulletKind::ActorHit => {}
        }
        self.push_bullet(BulletRecord {
            id: bullet_id,
            tick,
            shooter,
            origin: origin.to_array(),
            end: end.to_array(),
            kind,
            seed,
            target: None,
            damage: 0.0,
        });
        self.push_event(ShotEvent::BulletImpact {
            tick,
            normal: hit.hit.then_some(hit.normal.to_array()),
            surface: hit.surface,
            shooter,
            bullet: bullet_id,
            kind,
            point: end.to_array(),
            target: None,
        });
        false
    }
}
