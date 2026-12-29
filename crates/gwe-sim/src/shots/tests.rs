//! Tests of the Shot/Bullet Manager simulation core.

use std::time::Instant;

use gwe_physics::Vec3;
use gwe_world::snapshot as container;

use super::*;
use crate::sim::{SimConfig, WorldSim};

const ROOT: &str = r"D:\Games\GlobalWarRust";
const EYE: f32 = 0.6;

/// The world-sim tests need the real game assets; they are skipped when the
/// default asset root is not present on the machine.
fn level_available() -> bool {
    let ok = std::path::Path::new(ROOT).join("gamedata").join("levels").exists();
    if !ok {
        eprintln!("skipping: no game assets at {ROOT}");
    }
    ok
}

fn shots_config(agents: usize) -> SimConfig {
    SimConfig {
        root: ROOT.to_owned(),
        level: "labx8".to_owned(),
        agents,
        hz: 60,
        plan_budget: 16,
        plan_budget_us: 0,
        nav_budget: 32,
        nav_budget_us: 0,
        no_nav: false,
        ..SimConfig::default()
    }
}

/// Default weapon without spread/recoil (exact ray hits in tests).
fn no_spread_config() -> ShotWeaponConfig {
    let mut c = ShotWeaponConfig::new(60);
    c.spread_deg = 0.0;
    c.recoil_step_deg = 0.0;
    c
}

/// Statistics without the wall-clock phase timers (deterministic comparison).
fn stats_core(s: &ShotStats) -> ShotStats {
    let mut c = *s;
    c.phase_ticks = 0;
    c.phase_ns_sum = 0;
    c
}

fn eye(sim: &WorldSim, agent: usize) -> [f32; 3] {
    let p = sim.agent_position(agent).expect("agent position");
    [p.x, p.y + EYE, p.z]
}

/// Finds an origin 2 m from `target`'s eye with a clear static LOS and no other
/// agent capsule on the segment (returns `(origin, direction to the eye)`).
fn find_clear_shot(sim: &WorldSim, target: usize) -> Option<([f32; 3], [f32; 3])> {
    let te = eye(sim, target);
    let others: Vec<[f32; 3]> = (0..sim.agent_count())
        .filter(|&j| j != target)
        .map(|j| eye(sim, j))
        .collect();
    for k in 0..8 {
        let ang = k as f32 * std::f32::consts::TAU / 8.0;
        let dir = [ang.cos(), 0.0, ang.sin()];
        let origin = [
            te[0] - dir[0] * 2.0,
            te[1],
            te[2] - dir[2] * 2.0,
        ];
        if !sim.net_line_of_sight(origin, target) {
            continue;
        }
        // Reject directions with another agent capsule close to the segment.
        let blocked = others.iter().any(|o| {
            let dx = o[0] - origin[0];
            let dz = o[2] - origin[2];
            let seg = 2.0f32;
            let t = (dx * dir[0] + dz * dir[2]).clamp(0.0, seg);
            let px = origin[0] + dir[0] * t;
            let pz = origin[2] + dir[2] * t;
            let d2 = (o[0] - px).powi(2) + (o[2] - pz).powi(2);
            let dy = (o[1] - origin[1]).abs();
            d2 < 0.8 * 0.8 && dy < 1.2
        });
        if blocked {
            continue;
        }
        return Some((origin, [te[0] - origin[0], te[1] - origin[1], te[2] - origin[2]]));
    }
    None
}

#[test]
fn rng_and_spread_are_deterministic() {
    // SplitMix64 stream: same seed identical, different seed differs.
    let mut a = 0x1234_5678_9ABC_DEF0u64;
    let mut b = a;
    let mut c = a ^ 0xFF;
    let mut seq_a = [0u64; 16];
    for v in seq_a.iter_mut() {
        *v = next_u64(&mut a);
    }
    for (i, v) in seq_a.iter().enumerate() {
        assert_eq!(next_u64(&mut b), *v, "same seed draw {i}");
        assert_ne!(next_u64(&mut c), *v, "different seed draw {i}");
    }
    // Spread: deterministic from the seed, bounded by the cone, seed changes.
    let dir = Vec3::new(1.0, 0.0, 0.0);
    let cone = 2.0f32.to_radians();
    let mut r1 = 0xDEAD_BEEF_CAFE_F00Du64;
    let mut r2 = r1;
    let mut r3 = r1 ^ 0x1;
    let mut seeds = std::collections::HashSet::new();
    let cos_min = cone.cos() - 1e-4;
    for i in 0..256 {
        let (d1, s1) = spread_direction(dir, cone, &mut r1);
        let (d2, s2) = spread_direction(dir, cone, &mut r2);
        let (d3, s3) = spread_direction(dir, cone, &mut r3);
        assert_eq!(d1.to_array(), d2.to_array(), "spread {i} deterministic");
        assert_eq!(s1, s2, "spread seed {i} deterministic");
        assert_ne!((d1.to_array(), s1), (d3.to_array(), s3), "spread {i} differs by seed");
        assert!((d1.length() - 1.0).abs() < 1e-4, "unit direction {i}");
        assert!(d1.dot(dir) >= cos_min, "spread {i} outside the cone: {}", d1.dot(dir));
        seeds.insert(s1);
    }
    assert!(seeds.len() > 200, "FX seeds must vary: {}", seeds.len());
    // Zero cone keeps the direction but still advances the RNG.
    let mut r4 = 77u64;
    let before = r4;
    let (d0, _) = spread_direction(dir, 0.0, &mut r4);
    assert_eq!(d0.to_array(), dir.to_array());
    assert_ne!(r4, before);
}

#[test]
fn cooldown_dry_fire_and_reload() {
    let mut m = ShotManager::new(60);
    assert!(!m.active());
    assert!(!m.dirty());
    let slot = m.add_shooter(7, 1, Some(0), 42);
    assert_eq!(slot, 0);
    assert!(m.dirty());
    assert!(!m.active());
    let origin = Vec3::new(0.0, 1.5, 0.0);
    let dir = Vec3::new(1.0, 0.0, 0.0);
    // First shot at tick 0.
    assert!(matches!(
        m.resolve_fire(slot, origin, dir, 0),
        FireDecision::Fire { .. }
    ));
    assert_eq!(m.shooters[0].magazine, 29);
    assert_eq!(m.shooters[0].next_fire_tick, 6);
    assert_eq!(m.shooters[0].last_shot_tick, 0);
    assert!((m.shooters[0].recoil_deg - SHOT_RECOIL_STEP_DEG).abs() < 1e-6);
    // Cooldown reject at tick 1: no round consumed, no RNG draw.
    let rng_before = m.shooters[0].rng;
    assert!(matches!(
        m.resolve_fire(slot, origin, dir, 1),
        FireDecision::Rejected
    ));
    assert_eq!(m.shooters[0].magazine, 29);
    assert_eq!(m.shooters[0].rng, rng_before);
    assert_eq!(m.stats.cooldown_rejects, 1);
    assert_eq!(m.stats.rejected, 1);
    // Tick 6 fires again, recoil grows.
    assert!(matches!(
        m.resolve_fire(slot, origin, dir, 6),
        FireDecision::Fire { .. }
    ));
    assert_eq!(m.shooters[0].magazine, 28);
    assert!((m.shooters[0].recoil_deg - 2.0 * SHOT_RECOIL_STEP_DEG).abs() < 1e-6);
    // Empty the magazine (28 more rounds every 6 ticks).
    for k in 2..30u64 {
        assert!(matches!(
            m.resolve_fire(slot, origin, dir, k * 6),
            FireDecision::Fire { .. }
        ));
    }
    assert_eq!(m.shooters[0].magazine, 0);
    assert_eq!(m.stats.shots, 30);
    // Dry fire: no round, no RNG draw, no cooldown change.
    let rng_before = m.shooters[0].rng;
    let next_before = m.shooters[0].next_fire_tick;
    assert!(matches!(
        m.resolve_fire(slot, origin, dir, 180),
        FireDecision::DryFire
    ));
    assert_eq!(m.shooters[0].rng, rng_before);
    assert_eq!(m.shooters[0].next_fire_tick, next_before);
    assert_eq!(m.stats.dry_fires, 1);
    assert!(matches!(m.events().last(), Some(ShotEvent::DryFire { .. })));
    // Reload: rejected fire while reloading, completion moves reserve → magazine.
    assert!(m.resolve_reload(slot, 181));
    assert_eq!(m.shooters[0].reload_end_tick, 301);
    assert!(m.active());
    assert!(matches!(
        m.resolve_fire(slot, origin, dir, 182),
        FireDecision::Rejected
    ));
    assert!(!m.resolve_reload(slot, 183), "second reload is rejected");
    assert_eq!(m.stats.reloads_started, 1);
    m.advance_reloads(300);
    assert_eq!(m.shooters[0].magazine, 0, "reload not finished at tick 300");
    m.advance_reloads(301);
    assert_eq!(m.shooters[0].magazine, 30);
    assert_eq!(m.shooters[0].reserve, 60);
    assert_eq!(m.shooters[0].reload_end_tick, NO_TICK);
    assert_eq!(m.stats.reloads_done, 1);
    assert!(matches!(
        m.events().last(),
        Some(ShotEvent::Reloaded {
            magazine: 30,
            reserve: 60,
            ..
        })
    ));
    assert!(!m.active(), "no commands and no reloads pending");
    // Long pause resets recoil to zero before the next shot.
    assert!((m.shooters[0].recoil_deg - SHOT_RECOIL_MAX_DEG).abs() < 1e-6);
    assert!(matches!(
        m.resolve_fire(slot, origin, dir, 301),
        FireDecision::Fire { .. }
    ));
    assert!((m.shooters[0].recoil_deg - SHOT_RECOIL_STEP_DEG).abs() < 1e-6);
    // Nothing to reload when the magazine is full / reserve empty.
    let mut cfg = ShotWeaponConfig::new(60);
    cfg.reserve_cap = 0;
    let s2 = m.add_shooter_with(8, 2, None, 99, cfg);
    assert!(!m.resolve_reload(s2, 400));
    assert!(matches!(
        m.events().last(),
        Some(ShotEvent::Rejected {
            reason: ShotReject::NothingToReload,
            ..
        })
    ));
    // Unknown shooter and bad direction.
    assert!(matches!(
        m.resolve_fire(99, origin, dir, 0),
        FireDecision::Rejected
    ));
    assert!(matches!(
        m.resolve_fire(s2, origin, Vec3::ZERO, 0),
        FireDecision::Rejected
    ));
    assert!(matches!(
        m.resolve_fire(s2, Vec3::new(f32::NAN, 0.0, 0.0), dir, 0),
        FireDecision::Rejected
    ));
    assert_eq!(m.shooters[1].magazine, cfg.magazine_cap);
}

#[test]
fn bounded_pools_and_queues() {
    // Command queue cap.
    let mut m = ShotManager::new(60);
    let slot = m.add_shooter(1, 0, None, 1);
    let cmd = ShotCommand::fire(slot, [0.0, 1.5, 0.0], [1.0, 0.0, 0.0]);
    for _ in 0..SHOT_COMMAND_CAP {
        assert!(m.queue_command(cmd, 0));
    }
    assert!(!m.queue_command(cmd, 0));
    assert_eq!(m.stats.queue_dropped, 1);
    assert_eq!(m.pending_commands(), SHOT_COMMAND_CAP);
    assert!(matches!(
        m.events().last(),
        Some(ShotEvent::Rejected {
            reason: ShotReject::QueueFull,
            ..
        })
    ));
    // Event queue cap.
    let mut m = ShotManager::new(60);
    for i in 0..(SHOT_EVENT_CAP + 10) {
        m.push_event(ShotEvent::Rejected {
            tick: i as u64,
            shooter: 0,
            reason: ShotReject::Cooldown,
        });
    }
    assert_eq!(m.events().len(), SHOT_EVENT_CAP);
    assert_eq!(m.stats.events_dropped, 10);
    m.clear_events();
    assert!(m.events().is_empty());
    // Bullet pool: bounded at 256, oldest evicted and counted.
    let mut m = ShotManager::new(60);
    for id in 1..=300u64 {
        m.push_bullet(BulletRecord {
            id,
            tick: id,
            shooter: 0,
            origin: [0.0; 3],
            end: [1.0, 0.0, 0.0],
            kind: BulletKind::Miss,
            seed: id as u32,
            target: None,
            damage: 0.0,
        });
    }
    assert_eq!(m.bullet_count(), SHOT_BULLET_POOL);
    assert_eq!(m.bullet_count(), 256);
    assert_eq!(m.stats.bullets_evicted, 44);
    let ids: Vec<u64> = m.bullets().map(|b| b.id).collect();
    assert_eq!(ids.len(), 256);
    assert_eq!(ids[0], 45, "oldest record kept is #45");
    assert_eq!(ids[255], 300);
    for (k, id) in ids.iter().enumerate() {
        assert_eq!(*id, 45 + k as u64, "ring order oldest -> newest");
    }
    assert_eq!(m.latest_bullet().map(|b| b.id), Some(300));
}

#[test]
fn active_flag_tracks_pending_work() {
    let mut m = ShotManager::new(60);
    assert!(!m.active());
    let slot = m.add_shooter(1, 0, None, 5);
    assert!(!m.active(), "registering a shooter is not tick work");
    let origin = Vec3::new(0.0, 1.5, 0.0);
    let dir = Vec3::new(0.0, 1.0, 0.0);
    assert!(m.queue_command(ShotCommand::fire(slot, [0.0; 3], [1.0, 0.0, 0.0]), 0));
    assert!(m.active());
    // Drain the queue the way `WorldSim::shots_phase` does.
    m.commands.clear();
    assert!(!m.active());
    assert!(matches!(
        m.resolve_fire(slot, origin, dir, 0),
        FireDecision::Fire { .. }
    ));
    assert!(m.resolve_reload(slot, 1));
    assert!(m.active(), "reload in progress");
    m.advance_reloads(1 + m.shooters[0].config.reload_ticks);
    assert!(!m.active(), "reload finished");
}

#[test]
fn hitscan_hit_applies_damage_once() {
    if !level_available() {
        return;
    }
    let config = shots_config(16);
    let mut sim = WorldSim::new(&config).expect("world sim must build");
    // One idle tick populates the physics broad phase with the agent capsules
    // (the backend inserts them into the BVH on the first `physics.step`).
    sim.tick();
    let target = 3usize;
    let (origin, dir) = find_clear_shot(&sim, target).expect("clear line to target");
    let slot = sim.add_shooter_with(100, 0, None, 7, no_spread_config());
    let hp_before = sim.agent_hp(target);
    assert!((hp_before - 100.0).abs() < 1e-3, "hp {hp_before}");
    let te = eye(&sim, target);
    // Two fire commands in the same tick: the second one is rejected by the
    // cooldown, so the damage is applied exactly once.
    assert!(sim.queue_fire(slot, origin, dir));
    assert!(sim.queue_fire(slot, origin, dir));
    sim.tick();
    let hp_after = sim.agent_hp(target);
    assert!(
        (hp_before - hp_after - SHOT_DAMAGE).abs() < 1e-3,
        "hp {hp_before} -> {hp_after}"
    );
    assert_eq!(sim.counters.shots, 1);
    assert_eq!(sim.counters.hits, 1);
    assert!((sim.counters.damage_total - SHOT_DAMAGE as f64).abs() < 1e-6);
    let st = sim.shots().stats;
    assert_eq!(st.shots, 1);
    assert_eq!(st.hits, 1);
    assert_eq!(st.cooldown_rejects, 1);
    assert_eq!(st.misses, 0);
    assert_eq!(st.level_impacts, 0);
    assert_eq!(st.rejected, 1);
    let mut fired = 0;
    let mut impacts = Vec::new();
    let mut damage = Vec::new();
    for ev in sim.shot_events() {
        match *ev {
            ShotEvent::ShotFired {
                shooter, ammo, ..
            } => {
                assert_eq!(shooter, slot);
                assert_eq!(ammo, 29);
                fired += 1;
            }
            ShotEvent::BulletImpact {
                kind, target: t, ..
            } => impacts.push((kind, t)),
            ShotEvent::Damage {
                target: t,
                amount,
                hp_before: hb,
                hp_after: ha,
                killed,
                ..
            } => damage.push((t, amount, hb, ha, killed)),
            _ => {}
        }
    }
    assert_eq!(fired, 1);
    assert_eq!(impacts, vec![(BulletKind::ActorHit, Some(target as u32))]);
    assert_eq!(damage.len(), 1);
    let (t, amount, hb, ha, killed) = damage[0];
    assert_eq!(t, target as u32);
    assert_eq!(amount, SHOT_DAMAGE);
    assert_eq!(hb.to_bits(), hp_before.to_bits());
    assert_eq!(ha.to_bits(), hp_after.to_bits());
    assert!(!killed);
    let bullet = *sim.shots().latest_bullet().expect("bullet record");
    assert_eq!(bullet.id, 1);
    assert_eq!(bullet.kind, BulletKind::ActorHit);
    assert_eq!(bullet.target, Some(target as u32));
    assert_eq!(bullet.damage, SHOT_DAMAGE);
    assert_eq!(bullet.origin, origin);
    let d = ((bullet.end[0] - te[0]).powi(2)
        + (bullet.end[1] - te[1]).powi(2)
        + (bullet.end[2] - te[2]).powi(2))
    .sqrt();
    assert!(d < 1.5, "bullet ended {d} m from the target eye");
    // Without a shooter actor the minimal authoritative path runs: no combat
    // attribution on the victim.
    assert!(sim.agents[target].combat.last_attacker.is_none());
    // No extra damage on the following idle ticks.
    for _ in 0..10 {
        sim.tick();
    }
    assert_eq!(sim.agent_hp(target).to_bits(), hp_after.to_bits());
    assert_eq!(sim.shots().stats.hits, 1);
}

#[test]
fn hitscan_miss_and_level_occlusion() {
    if !level_available() {
        return;
    }
    let config = shots_config(16);
    let mut sim = WorldSim::new(&config).expect("world sim must build");
    let slot = sim.add_shooter_with(101, 0, None, 11, no_spread_config());
    let (min, max) = sim.level_bounds();
    let cx = (min.x + max.x) * 0.5;
    let cz = (min.z + max.z) * 0.5;
    // 1) Miss: high above the level, pointing straight up.
    let origin = [cx, max.y + 10.0, cz];
    assert!(sim.queue_fire(slot, origin, [0.0, 1.0, 0.0]));
    sim.tick();
    let bullet = *sim.shots().latest_bullet().expect("bullet");
    assert_eq!(bullet.kind, BulletKind::Miss);
    assert_eq!(bullet.target, None);
    assert_eq!(bullet.damage, 0.0);
    assert!((bullet.end[1] - (origin[1] + SHOT_RANGE)).abs() < 1e-2);
    assert_eq!(sim.shots().stats.misses, 1);
    assert_eq!(sim.shots().stats.hits, 0);
    // 2) Level impact: below the floor pointing up (hits the level trimesh).
    for _ in 0..5 {
        sim.tick();
    }
    let origin2 = [cx, min.y - 5.0, cz];
    assert!(sim.queue_fire(slot, origin2, [0.0, 1.0, 0.0]));
    sim.tick();
    let bullet = *sim.shots().latest_bullet().unwrap();
    assert_eq!(bullet.kind, BulletKind::LevelImpact);
    assert_eq!(bullet.target, None);
    assert_eq!(bullet.damage, 0.0);
    assert!(bullet.end[1] <= min.y + 1.0, "end y {}", bullet.end[1]);
    assert_eq!(sim.shots().stats.level_impacts, 1);
    // 3) Occlusion: the floor between the origin and the agent stops the
    // bullet before it can reach the target (no damage).
    let target = 5usize;
    for _ in 0..5 {
        sim.tick();
    }
    let te = eye(&sim, target);
    let hp_before = sim.agent_hp(target);
    let origin3 = [te[0], min.y - 5.0, te[2]];
    let dir3 = [te[0] - origin3[0], te[1] - origin3[1], te[2] - origin3[2]];
    assert!(sim.queue_fire(slot, origin3, dir3));
    sim.tick();
    let bullet = *sim.shots().latest_bullet().unwrap();
    assert_eq!(bullet.kind, BulletKind::LevelImpact, "floor must occlude the target");
    assert_eq!(bullet.target, None);
    assert_eq!(sim.agent_hp(target).to_bits(), hp_before.to_bits());
    assert_eq!(sim.shots().stats.hits, 0);
    assert_eq!(sim.shots().stats.level_impacts, 2);
    assert!(sim.shot_events().iter().all(|ev| !matches!(ev, ShotEvent::Damage { .. })));
}

#[test]
fn shot_damage_uses_the_combat_reaction_path() {
    if !level_available() {
        return;
    }
    let mut config = shots_config(16);
    config.combat = true;
    let mut sim = WorldSim::new(&config).expect("world sim must build");
    // One idle tick populates the physics broad phase with the agent capsules.
    sim.tick();
    // Find a shooter actor / target pair whose ray from the shooter's eye
    // (own capsule excluded) hits the target capsule directly.
    let mut pair = None;
    'outer: for a in 0..sim.agent_count() {
        let se = eye(&sim, a);
        let ca = sim.agents[a].character;
        for t in 0..sim.agent_count() {
            if t == a {
                continue;
            }
            let te = eye(&sim, t);
            let dir = [te[0] - se[0], te[1] - se[1], te[2] - se[2]];
            let len = (dir[0] * dir[0] + dir[1] * dir[1] + dir[2] * dir[2]).sqrt();
            if len < 1.0 || len > SHOT_RANGE {
                continue;
            }
            let hit = sim.physics.cast_ray_excluding(
                Vec3::from_array(se),
                Vec3::from_array(dir),
                SHOT_RANGE,
                None,
                Some(ca),
            );
            if hit.hit && hit.character == Some(sim.agents[t].character) {
                pair = Some((a, t, se, dir));
                break 'outer;
            }
        }
    }
    let Some((shooter_actor, target, se, dir)) = pair else {
        eprintln!("skipping: no clear actor-to-actor shot line in the fixture");
        return;
    };
    let slot = sim.add_shooter_with(200, 0, Some(shooter_actor), 21, no_spread_config());
    let hp_before = sim.agent_hp(target);
    assert!(sim.queue_fire(slot, se, dir));
    sim.tick();
    let hp_after = sim.agent_hp(target);
    assert!(
        (hp_before - hp_after - SHOT_DAMAGE).abs() < 1e-3,
        "hp {hp_before} -> {hp_after}"
    );
    // The full combat path ran: attribution + reveal/panic state updated.
    let c = &sim.agents[target].combat;
    assert_eq!(c.last_attacker, Some(shooter_actor as u32));
    assert_eq!(c.last_damaged_tick, 1);
    assert_eq!(sim.shots().stats.hits, 1);
}

#[test]
fn shots_snapshot_roundtrip() {
    if !level_available() {
        return;
    }
    let config = shots_config(16);
    let mut a = WorldSim::new(&config).expect("world sim must build");
    let s0 = a.add_shooter(11, 0, None, 1234);
    let s1 = a.add_shooter(22, 1, Some(2), 5678);
    let (min, max) = a.level_bounds();
    let origin = [(min.x + max.x) * 0.5, max.y + 10.0, (min.z + max.z) * 0.5];
    for tick in 0..20u64 {
        if tick % 6 == 0 {
            assert!(a.queue_fire(s0, origin, [0.0, 1.0, 0.0]));
        }
        if tick % 5 == 0 {
            assert!(a.queue_fire(s1, origin, [0.0, 0.0, 1.0]));
        }
        if tick == 10 {
            assert!(a.queue_reload(s0));
        }
        a.tick();
        a.clear_shot_events();
    }
    assert!(a.shots().stats.shots > 0);
    let bytes = a.save_snapshot().expect("save_snapshot");
    let parsed = container::parse_container(&bytes).expect("valid container");
    assert_eq!(parsed.section_count(), 10, "used shot manager adds the Shots section");
    assert!(parsed.section(SECTION_SHOTS).is_some());
    let mut b = WorldSim::from_snapshot(&config, &bytes).expect("from_snapshot");
    assert_eq!(b.shots().shooters, a.shots().shooters);
    assert_eq!(stats_core(&b.shots().stats), stats_core(&a.shots().stats));
    assert!(b.shots().dirty());
    // Transient outputs (bullet pool / events) are not serialised.
    assert_eq!(b.shots().bullet_count(), 0);
    // Continuation with the same commands stays identical.
    for tick in 20..50u64 {
        if tick % 6 == 0 {
            a.queue_fire(s0, origin, [0.0, 1.0, 0.0]);
            b.queue_fire(s0, origin, [0.0, 1.0, 0.0]);
        }
        if tick == 25 {
            a.queue_reload(s0);
            b.queue_reload(s0);
        }
        if tick % 5 == 0 {
            a.queue_fire(s1, origin, [0.0, 0.0, 1.0]);
            b.queue_fire(s1, origin, [0.0, 0.0, 1.0]);
        }
        a.tick();
        b.tick();
        a.clear_shot_events();
        b.clear_shot_events();
    }
    assert_eq!(stats_core(&b.shots().stats), stats_core(&a.shots().stats));
    assert_eq!(b.shots().shooters, a.shots().shooters);
    let ba: Vec<BulletRecord> = a.shots().bullets().cloned().collect();
    let bb: Vec<BulletRecord> = b.shots().bullets().cloned().collect();
    let ba_post: Vec<&BulletRecord> = ba.iter().filter(|x| x.tick >= 20).collect();
    let bb_post: Vec<&BulletRecord> = bb.iter().filter(|x| x.tick >= 20).collect();
    assert_eq!(ba_post.len(), bb_post.len());
    assert!(ba_post.len() > 0);
    for (x, y) in ba_post.iter().zip(bb_post.iter()) {
        assert_eq!(x, y);
    }
    // A world without shot commands keeps the 7-section snapshot; loading it
    // into a used world resets the shot state.
    let mut plain = WorldSim::new(&config).expect("world sim must build");
    plain.tick();
    let plain_bytes = plain.save_snapshot().expect("save_snapshot");
    let plain_parsed = container::parse_container(&plain_bytes).expect("valid container");
    assert_eq!(plain_parsed.section_count(), 9);
    assert!(plain_parsed.section(SECTION_SHOTS).is_none());
    let restored = WorldSim::from_snapshot(&config, &plain_bytes).expect("from_snapshot");
    assert_eq!(restored.shots().shooters.len(), 0);
    assert!(!restored.shots().dirty());
}

#[test]
fn shots_are_deterministic_and_commands_differ() {
    if !level_available() {
        return;
    }
    let config = shots_config(16);
    let run = |aim: [f32; 3]| -> (Vec<ShotEvent>, Vec<BulletRecord>, ShotStats, Vec<f32>) {
        let mut sim = WorldSim::new(&config).expect("world sim must build");
        let slot = sim.add_shooter_with(1, 0, Some(0), 4242, ShotWeaponConfig::new(60));
        let (min, max) = sim.level_bounds();
        let origin = [(min.x + max.x) * 0.5, max.y + 10.0, (min.z + max.z) * 0.5];
        let mut events = Vec::new();
        for tick in 0..60u64 {
            if tick % 6 == 0 {
                sim.queue_fire(slot, origin, aim);
            }
            if tick == 20 {
                sim.queue_reload(slot);
            }
            sim.tick();
            sim.drain_shot_events_into(&mut events);
        }
        let bullets: Vec<BulletRecord> = sim.shots().bullets().cloned().collect();
        let hp: Vec<f32> = (0..sim.agent_count()).map(|i| sim.agent_hp(i)).collect();
        (events, bullets, stats_core(&sim.shots().stats), hp)
    };
    let (ea, ba, sa, ha) = run([0.0, 1.0, 0.0]);
    let (eb, bb, sb, hb) = run([0.0, 1.0, 0.0]);
    assert!(sa.shots > 0, "scenario must fire shots");
    assert_eq!(sa, sb, "same seed/commands -> identical stats");
    assert_eq!(ba, bb, "same seed/commands -> identical bullet records");
    assert_eq!(ea, eb, "same seed/commands -> identical events");
    assert_eq!(ha, hb, "same seed/commands -> identical agent hp");
    // A different command (different aim) changes the bullet records.
    let (ec, bc, sc, _) = run([0.0, 0.0, 1.0]);
    assert_eq!(sc.shots, sa.shots);
    assert_ne!(ec, ea, "different aim -> different events");
    assert_ne!(bc, ba, "different aim -> different bullet records");
    assert!(bc.iter().any(|b| b.seed != ba[0].seed || b.end != ba[0].end));
}

#[test]
fn microbench_shots_per_tick() {
    // Manager-only spread/RNG/state cost (no physics, always runs).
    let mut m = ShotManager::new(60);
    let mut cfg = ShotWeaponConfig::new(60);
    cfg.interval_ticks = 1;
    cfg.magazine_cap = 20_000;
    cfg.reserve_cap = 0;
    let slot = m.add_shooter_with(1, 0, None, 99, cfg);
    let origin = Vec3::new(0.0, 1.5, 0.0);
    let dir = Vec3::new(1.0, 0.0, 0.0);
    const N: u64 = 20_000;
    let start = Instant::now();
    for tick in 0..N {
        let d = m.resolve_fire(slot, origin, dir, tick);
        assert!(matches!(d, FireDecision::Fire { .. }));
        m.clear_events();
    }
    let ns = start.elapsed().as_nanos() as u64;
    assert_eq!(m.stats.shots, N);
    eprintln!(
        "shots microbench (manager): {N} resolve_fire in {:.3} ms = {:.0} ns/shot ({:.3} us/shot)",
        ns as f64 / 1e6,
        ns as f64 / N as f64,
        ns as f64 / N as f64 / 1e3
    );
    assert!(ns / N < 5_000, "resolve_fire too slow: {} ns/shot", ns / N);

    if !level_available() {
        return;
    }
    // Full tick phase: 8 shooters firing every tick (interval 1) for 100 ticks.
    let config = shots_config(16);
    let mut sim = WorldSim::new(&config).expect("world sim must build");
    let mut wcfg = ShotWeaponConfig::new(60);
    wcfg.interval_ticks = 1;
    wcfg.magazine_cap = 1_000;
    wcfg.reserve_cap = 0;
    let mut slots = Vec::new();
    for k in 0..8u32 {
        slots.push(sim.add_shooter_with(100 + k as u64, k, None, 1000 + k as u64, wcfg));
    }
    let (min, max) = sim.level_bounds();
    let origin = [(min.x + max.x) * 0.5, max.y + 10.0, (min.z + max.z) * 0.5];
    const TICKS: u64 = 100;
    let wall = Instant::now();
    for _ in 0..TICKS {
        for &slot in &slots {
            sim.queue_fire(slot, origin, [0.0, 1.0, 0.0]);
        }
        sim.tick();
        sim.clear_shot_events();
    }
    let wall_ns = wall.elapsed().as_nanos() as u64;
    let st = sim.shots().stats;
    assert_eq!(st.phase_ticks, TICKS);
    assert_eq!(st.shots, TICKS * 8);
    let avg_us = st.phase_ns_sum as f64 / st.phase_ticks as f64 / 1e3;
    let ns_shot = st.phase_ns_sum as f64 / st.shots as f64;
    eprintln!(
        "shots microbench (sim): 8 shots/tick x {TICKS} ticks = {} shots, phase {:.3} us/tick, {:.0} ns/shot (whole tick incl. world: {:.1} us/tick)",
        st.shots,
        avg_us,
        ns_shot,
        wall_ns as f64 / TICKS as f64 / 1e3
    );
    assert!(avg_us < 2_000.0, "shot phase too slow: {avg_us} us/tick");
    assert_eq!(sim.shots().bullet_count(), SHOT_BULLET_POOL);
    assert!(st.bullets_evicted > 0);
}

/// Plan 98 E1: the combat path publishes the same confirmed fact pair as the
/// bullet paths — `ShotFired` with its real FX seed and remaining magazine,
/// then `BulletImpact` with a real bullet id — and touches only the event
/// queue, the bullet pool and the id counter.
#[test]
fn combat_shot_emits_shot_fired_and_bullet_impact_pair() {
    let mut m = ShotManager::new(60);
    let origin = [1.0, 1.5, -2.0];
    let dir = [0.0, 0.0, -1.0];
    let end = [1.0, 1.5, -31.0];
    assert!(m.push_combat_shot(
        11,
        3,
        origin,
        dir,
        0xABCD,
        29,
        BulletKind::ActorHit,
        end,
        Some(4),
        3.5,
    ));
    let ev = m.events().to_vec();
    assert_eq!(ev.len(), 2, "one fact pair per shot: {ev:?}");
    assert_eq!(
        ev[0],
        ShotEvent::ShotFired {
            bullet: 1,
            tick: 11,
            shooter: 3,
            actor: Some(3),
            origin,
            direction: dir,
            seed: 0xABCD,
            ammo: 29,
        }
    );
    assert_eq!(
        ev[1],
        ShotEvent::BulletImpact {
            tick: 11,
            normal: None,
            surface: None,
            shooter: 3,
            bullet: 1,
            kind: BulletKind::ActorHit,
            point: end,
            target: Some(4),
        }
    );
    assert_eq!(m.bullet_count(), 1);
    let rec = m.latest_bullet().expect("bullet record");
    assert_eq!(rec.id, 1);
    assert_eq!(rec.tick, 11);
    assert_eq!(rec.seed, 0xABCD);
    assert_eq!(rec.damage, 3.5);
    assert_eq!(rec.kind, BulletKind::ActorHit);
    assert_eq!(rec.target, Some(4));
    // Only the event queue, the pool and the id counter moved.
    assert_eq!(m.stats.shots, 0);
    assert_eq!(m.stats.commands, 0);
    assert_eq!(m.stats.events_dropped, 0);
    assert!(!m.dirty());
    // A second shot allocates the next bullet id.
    assert!(m.push_combat_shot(
        12,
        3,
        origin,
        dir,
        0xABCD,
        28,
        BulletKind::Miss,
        end,
        None,
        0.0,
    ));
    assert_eq!(m.events().len(), 4);
    assert!(matches!(
        m.events()[3],
        ShotEvent::BulletImpact { bullet: 2, .. }
    ));
}

/// Plan 98 A/1: the bounded event queue refuses overflow explicitly (returns
/// `false` and counts the dropped event), a combat fact pair is refused
/// atomically without consuming a bullet id, and draining hands every event
/// over exactly once.
#[test]
fn event_queue_refuses_explicitly_and_drains_once() {
    let mut m = ShotManager::new(60);
    for i in 0..SHOT_EVENT_CAP {
        let ev = ShotEvent::DryFire {
            tick: i as u64,
            shooter: 0,
            actor: None,
        };
        assert!(m.push_event(ev), "event {i} fits");
    }
    assert_eq!(m.events().len(), SHOT_EVENT_CAP);
    assert_eq!(m.stats.events_dropped, 0);
    assert!(!m.push_event(ShotEvent::DryFire {
        tick: 1,
        shooter: 0,
        actor: None
    }));
    assert_eq!(m.stats.events_dropped, 1);
    // Full queue: the whole combat fact pair is refused, no bullet id spent.
    assert!(!m.push_combat_shot(
        1,
        0,
        [0.0; 3],
        [0.0, 0.0, -1.0],
        7,
        29,
        BulletKind::Miss,
        [0.0, 0.0, -1.0],
        None,
        0.0,
    ));
    assert_eq!(m.stats.events_dropped, 3);
    assert_eq!(m.bullet_count(), 0);
    assert_eq!(m.events().len(), SHOT_EVENT_CAP);

    let mut drained = Vec::new();
    for _ in 0..2 {
        for &ev in m.events() {
            drained.push(ev);
        }
        m.clear_events();
        m.clear_events();
    }
    assert_eq!(drained.len(), SHOT_EVENT_CAP, "each fact exactly once");
    for (i, ev) in drained.iter().enumerate() {
        assert_eq!(
            *ev,
            ShotEvent::DryFire {
                tick: i as u64,
                shooter: 0,
                actor: None,
            }
        );
    }
    assert!(m.events().is_empty());
}

#[test]
fn flight_restores_between_fire_and_impact_without_double_spending() {
    if !level_available() { return; }
    let mut sim = WorldSim::new(&shots_config(16)).unwrap();
    sim.tick();
    let target = 3;
    let (origin, dir) = find_clear_shot(&sim, target).unwrap();
    let slot = sim.add_shooter_with(100, 0, None, 7, no_spread_config());
    assert!(sim.set_shot_speed(sim.hz));
    let before = sim.shots().shooters[slot as usize].magazine;
    assert!(sim.queue_fire(slot, origin, dir));
    sim.tick();
    assert_eq!(sim.agent_hp(target), 100.);
    assert!(!sim.set_shot_speed(0));
    let snapshot = sim.encode_shots_section().unwrap().unwrap();
    let mut broken = snapshot.clone();
    let end = broken.len();
    broken[end-4..].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(sim.restore_shots_section(Some(&broken)).is_err());
    sim.restore_shots_section(Some(&snapshot)).unwrap();
    sim.tick();
    assert_eq!(sim.agent_hp(target), 100. - SHOT_DAMAGE);
    assert_eq!(sim.shots().shooters[slot as usize].magazine, before - 1);
    assert!(sim.set_shot_speed(0));
    sim.tick();
    assert_eq!(sim.agent_hp(target), 100. - SHOT_DAMAGE);
}
