//! Tests of the weapon wear/misfire/repair core (`shots/mod.rs`,
//! `shots/wear.rs`, `shots/types.rs`, `shots/world.rs`). Manager-level tests
//! always run; `WorldSim` tests are skipped when the game assets are not
//! present (same as `shots/tests.rs`).

use std::time::Instant;

use gwe_physics::Vec3;

use super::*;
use crate::sim::{SimConfig, WorldSim};

const ROOT: &str = r"D:\Games\GlobalWarRust";

fn level_available() -> bool {
    let ok = std::path::Path::new(ROOT)
        .join("gamedata")
        .join("levels")
        .exists();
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

fn origin() -> Vec3 {
    Vec3::new(0.0, 1.5, 0.0)
}

fn dir() -> Vec3 {
    Vec3::new(1.0, 0.0, 0.0)
}

/// Weapon config with GW-like wear/misfire numbers (`w_aek.ltx`,
/// `w_abakan_n.ltx`: `condition_shot_dec = 0.0008`,
/// `fire_dispersion_condition_factor = 0.001`, `misfire_start_condition = 0.7`,
/// `misfire_start_prob = 0.007`, `misfire_end_condition = 0.05`,
/// `misfire_end_prob = 0.11`) and a 1-tick interval for tests.
fn gw_wear_config() -> ShotWeaponConfig {
    let mut c = ShotWeaponConfig::new(60);
    c.interval_ticks = 1;
    c.magazine_cap = 200;
    c.reserve_cap = 400;
    c.condition_shot_dec = 0.0008;
    c.condition_queue_shot_dec = 0.0008;
    c.fire_dispersion_condition_factor = 0.001;
    c.misfire_start_condition = 0.7;
    c.misfire_start_prob = 0.007;
    c.misfire_end_condition = 0.05;
    c.misfire_end_prob = 0.11;
    c
}

/// Weapon config with a constant 50% misfire chance at any condition.
fn half_misfire_config() -> ShotWeaponConfig {
    let mut c = ShotWeaponConfig::new(60);
    c.interval_ticks = 1;
    c.magazine_cap = 1000;
    c.reserve_cap = 0;
    c.misfire_start_condition = 1.0;
    c.misfire_start_prob = 0.5;
    c.misfire_end_condition = 0.0;
    c.misfire_end_prob = 0.5;
    c
}

/// Fires `n` rounds at ticks `start_tick + k` (1-tick interval configs).
fn fire_n(m: &mut ShotManager, slot: u32, start_tick: u64, n: u32) -> Vec<FireDecision> {
    let mut out = Vec::with_capacity(n as usize);
    for k in 0..u64::from(n) {
        out.push(m.resolve_fire(slot, origin(), dir(), start_tick + k));
    }
    out
}

#[test]
fn default_config_has_no_wear_misfire_or_condition_effects() {
    let c = ShotWeaponConfig::new(60);
    assert_eq!(c.condition_shot_dec, 0.0);
    assert_eq!(c.condition_queue_shot_dec, 0.0);
    assert_eq!(c.fire_dispersion_condition_factor, 0.0);
    assert_eq!(c.damage_condition_factor, 0.0);
    assert_eq!(c.misfire_start_condition, 0.0);
    assert_eq!(c.misfire_start_prob, 0.0);
    assert_eq!(c.misfire_end_condition, 0.0);
    assert_eq!(c.misfire_end_prob, 0.0);
    assert!(c.use_condition);
    assert_eq!(c.repair_type, ShotRepairType::Full);
    assert_eq!(c.condition_repair_cap, 1.0);
    assert!(!c.tri_state_reload);
    assert_eq!(c.reload_start_ticks, 30);
    assert_eq!(c.reload_mid_ticks, 30);
    assert_eq!(c.reload_end_ticks, 60);
    // Default misfire probability is 0 at every condition.
    for k in 0..=100 {
        assert_eq!(c.misfire_probability(k as f32 / 100.0), 0.0);
    }
    assert_eq!(c.condition_dispersion_factor(0.0), 1.0);
    assert_eq!(c.condition_damage_factor(0.0), 1.0);
    // 30 default shots: no wear, no misfire, unchanged damage and stream.
    let mut m = ShotManager::new(60);
    let slot = m.add_shooter_with(1, 0, None, 7, ShotWeaponConfig::new(60));
    for k in 0..30u64 {
        match m.resolve_fire(slot, origin(), dir(), k * 6) {
            FireDecision::Fire { damage, .. } => assert_eq!(damage, SHOT_DAMAGE),
            _ => panic!("default weapon must not jam or reject shot {k}"),
        }
    }
    assert_eq!(m.shooters[0].condition, 1.0);
    assert_eq!(m.shooters[0].misfires, 0);
    assert!(!m.shooters[0].misfire);
    assert_eq!(m.stats.misfires, 0);
    assert_eq!(m.stats.jam_clicks, 0);
    assert_eq!(m.stats.shots, 30);
    assert!(m
        .events()
        .iter()
        .all(|e| !matches!(e, ShotEvent::Misfire { .. } | ShotEvent::Jammed { .. })));
}

#[test]
fn condition_wear_clamps_and_respects_use_condition() {
    let mut cfg = ShotWeaponConfig::new(60);
    cfg.interval_ticks = 1;
    cfg.magazine_cap = 500;
    cfg.reserve_cap = 0;
    cfg.condition_shot_dec = 0.01;
    let mut m = ShotManager::new(60);
    let slot = m.add_shooter_with(1, 0, None, 3, cfg);
    assert_eq!(m.condition(slot), Some(1.0));
    fire_n(&mut m, slot, 0, 10);
    assert!(
        (m.shooters[0].condition - 0.9).abs() < 1e-5,
        "{}",
        m.shooters[0].condition
    );
    fire_n(&mut m, slot, 10, 200);
    assert_eq!(m.shooters[0].condition, 0.0, "wear clamps at 0");
    // A negative wear value never raises the condition. Plan 72 S4: the
    // shared invariant validator refuses such a config at registration, so
    // the clamp of the firing path is checked on an already registered
    // shooter whose wear value is written directly.
    let mut neg = ShotWeaponConfig::new(60);
    neg.interval_ticks = 1;
    neg.condition_shot_dec = -0.5;
    match m.try_add_shooter_with(2, 0, None, 4, neg) {
        Err(ShotRegisterError::InvalidState(msg)) => {
            assert!(msg.contains("condition_shot_dec"), "{msg}");
            assert_eq!(
                m.shooters.len(),
                1,
                "a refused registration registers nothing"
            );
        }
        other => panic!("negative wear must be refused at registration: {other:?}"),
    }
    // Register both remaining shooters while the manager state is still valid
    // (the S4 validator checks every registered shooter before a mutation).
    let mut off = ShotWeaponConfig::new(60);
    off.interval_ticks = 1;
    off.condition_shot_dec = 0.2;
    off.use_condition = false;
    let s3 = match m.try_add_shooter_with(3, 0, None, 5, off) {
        Ok(slot) => slot,
        Err(e) => panic!("use_condition=false registration refused: {e:?}"),
    };
    let mut ok_cfg = ShotWeaponConfig::new(60);
    ok_cfg.interval_ticks = 1;
    let s2 = match m.try_add_shooter_with(2, 0, None, 4, ok_cfg) {
        Ok(slot) => slot,
        Err(e) => panic!("valid registration refused: {e:?}"),
    };
    // The firing-path clamp is checked on an already registered shooter whose
    // wear value is written directly (registration would refuse it).
    m.shooters[s2 as usize].config.condition_shot_dec = -0.5;
    fire_n(&mut m, s2, 0, 3);
    assert_eq!(m.shooters[s2 as usize].condition, 1.0);
    // `use_condition = false` disables wear entirely.
    fire_n(&mut m, s3, 0, 5);
    assert_eq!(m.shooters[s3 as usize].condition, 1.0);
    assert_eq!(m.misfire_probability(s3), Some(0.0));
}

#[test]
fn misfire_probability_matches_xray_formula() {
    let c = gw_wear_config();
    let p = |cond: f32| c.misfire_probability(cond);
    assert_eq!(p(1.0), 0.0, "new weapon never jams");
    assert_eq!(p(0.71), 0.0, "above misfire_start_condition");
    assert!((p(0.7) - 0.007).abs() < 1e-6, "at start condition: {}", p(0.7));
    // Linear between (0.7, 0.007) and (0.05, 0.11).
    let mid = p(0.375);
    let expected = 0.007 + (0.7 - 0.375) * (0.11 - 0.007) / (0.7 - 0.05);
    assert!((mid - expected).abs() < 1e-5, "{mid} vs {expected}");
    assert!((p(0.05) - 0.11).abs() < 1e-6, "at end condition: {}", p(0.05));
    assert!((p(0.0) - 0.11).abs() < 1e-6, "below end condition");
    // Clamp to 0..=0.99 and off switch.
    let mut hi = c;
    hi.misfire_end_prob = 5.0;
    assert_eq!(hi.misfire_probability(0.0), SHOT_MISFIRE_MAX_PROB);
    let mut low = c;
    low.misfire_start_prob = -1.0;
    low.misfire_end_prob = -1.0;
    assert_eq!(low.misfire_probability(0.3), 0.0);
    let mut off = c;
    off.use_condition = false;
    assert_eq!(off.misfire_probability(0.0), 0.0);
    // start == end > 0: xray divides by `misfireStartCondition`.
    let mut eq = c;
    eq.misfire_start_condition = 0.5;
    eq.misfire_end_condition = 0.5;
    eq.misfire_start_prob = 0.01;
    eq.misfire_end_prob = 0.05;
    assert!((eq.misfire_probability(0.5) - 0.01).abs() < 1e-6);
    assert!((eq.misfire_probability(0.25) - 0.05).abs() < 1e-6)
}

#[test]
fn misfire_is_deterministic_by_seed_and_jams_the_weapon() {
    let run = |seed: u64| -> Vec<ShotEvent> {
        let mut m = ShotManager::new(60);
        let slot = m.add_shooter_with(1, 0, Some(0), seed, half_misfire_config());
        let mut events = Vec::new();
        for tick in 0..64u64 {
            let d = m.resolve_fire(slot, origin(), dir(), tick);
            if matches!(d, FireDecision::Misfire) {
                // Clear the jam directly to keep firing in this scenario.
                assert!(m.shooters[0].misfire);
                m.shooters[0].misfire = false;
            }
            events.extend_from_slice(m.events());
            m.clear_events();
        }
        events
    };
    let ea = run(42);
    let eb = run(42);
    let ec = run(43);
    assert_eq!(ea, eb, "same seed -> identical misfire stream");
    assert_ne!(ea, ec, "different seed -> different misfire stream");
    let misfires = ea
        .iter()
        .filter(|e| matches!(e, ShotEvent::Misfire { .. }))
        .count();
    let fired = ea
        .iter()
        .filter(|e| matches!(e, ShotEvent::ShotFired { .. }))
        .count();
    assert!(misfires > 5, "expected several misfires, got {misfires}");
    assert!(fired > 5, "expected several shots, got {fired}");
    assert_eq!(misfires + fired, 64);

    // A misfire consumes the cooldown but no round, and jams the weapon.
    let mut m = ShotManager::new(60);
    let slot = m.add_shooter_with(1, 0, None, 42, half_misfire_config());
    let mut jam_tick = None;
    for tick in 0..64u64 {
        let mag = m.shooters[0].magazine;
        let rng = m.shooters[0].rng;
        let d = m.resolve_fire(slot, origin(), dir(), tick);
        match d {
            FireDecision::Misfire => {
                assert_eq!(m.shooters[0].magazine, mag, "no round consumed");
                assert_eq!(m.shooters[0].next_fire_tick, tick + 1, "cooldown consumed");
                assert_eq!(m.shooters[0].last_shot_tick, tick);
                assert!(m.shooters[0].misfire);
                assert_eq!(m.shooters[0].misfires, 1);
                assert_eq!(m.stats.misfires, 1);
                assert_ne!(m.shooters[0].rng, rng, "one roll drawn");
                match m.events().last() {
                    Some(ShotEvent::Misfire {
                        tick: t,
                        shooter,
                        condition,
                        probability,
                        ..
                    }) => {
                        assert_eq!(*t, tick);
                        assert_eq!(*shooter, slot);
                        assert_eq!(*condition, 1.0);
                        assert_eq!(*probability, 0.5);
                    }
                    other => panic!("expected Misfire event, got {other:?}"),
                }
                jam_tick = Some(tick);
                break;
            }
            FireDecision::Fire { .. } => {
                assert_eq!(m.shooters[0].magazine, mag - 1);
                assert_ne!(m.shooters[0].rng, rng);
            }
            _ => panic!("unexpected decision at tick {tick}"),
        }
        m.clear_events();
    }
    let jam_tick = jam_tick.expect("50% misfire must jam within 64 shots");
    // Fire on a jammed weapon: click, no round, no RNG, no cooldown change.
    m.clear_events();
    let rng = m.shooters[0].rng;
    let next_fire = m.shooters[0].next_fire_tick;
    let mag = m.shooters[0].magazine;
    let tick = jam_tick + 1;
    assert!(matches!(
        m.resolve_fire(slot, origin(), dir(), tick),
        FireDecision::Jammed
    ));
    assert_eq!(m.shooters[0].rng, rng);
    assert_eq!(m.shooters[0].next_fire_tick, next_fire);
    assert_eq!(m.shooters[0].magazine, mag);
    let shots = m.stats.shots;
    assert_eq!(m.stats.jam_clicks, 1);
    assert_eq!(m.stats.shots, shots, "jam click is not a shot");
    assert!(matches!(
        m.events().last(),
        Some(ShotEvent::Jammed { tick: t, .. }) if *t == tick
    ));
}

#[test]
fn zero_probability_misfire_keeps_the_rng_stream() {
    let mut no_jam = ShotWeaponConfig::new(60);
    no_jam.interval_ticks = 1;
    no_jam.misfire_start_condition = 0.9;
    no_jam.misfire_start_prob = 0.0;
    no_jam.misfire_end_condition = 0.0;
    no_jam.misfire_end_prob = 0.0;
    let mut base = ShotWeaponConfig::new(60);
    base.interval_ticks = 1;
    let mut a = ShotManager::new(60);
    let sa = a.add_shooter_with(1, 0, None, 99, base);
    let mut b = ShotManager::new(60);
    let sb = b.add_shooter_with(1, 0, None, 99, no_jam);
    let mut c = ShotManager::new(60);
    let sc = c.add_shooter_with(1, 0, None, 99, half_misfire_config());
    let mut da = Vec::new();
    let mut db = Vec::new();
    let mut dc = Vec::new();
    for tick in 0..8u64 {
        for (m, slot, out) in [
            (&mut a, sa, &mut da),
            (&mut b, sb, &mut db),
            (&mut c, sc, &mut dc),
        ] {
            if let FireDecision::Fire {
                direction, seed, ..
            } = m.resolve_fire(slot, origin(), dir(), tick)
            {
                out.push((direction.to_array(), seed));
            } else {
                out.push(([0.0; 3], 0));
            }
        }
    }
    assert_eq!(da, db, "probability 0 must not draw the RNG");
    assert_ne!(da, dc, "probability > 0 adds a misfire draw");
}

#[test]
fn condition_affects_dispersion_and_damage() {
    let mut c = ShotWeaponConfig::new(60);
    c.spread_deg = 0.6;
    c.recoil_step_deg = 0.0;
    c.fire_dispersion_condition_factor = 1.0;
    c.damage_condition_factor = 0.5;
    c.interval_ticks = 1;
    c.magazine_cap = 500;
    c.reserve_cap = 0;
    assert!((c.condition_dispersion_factor(1.0) - 1.0).abs() < 1e-6);
    assert!((c.condition_dispersion_factor(0.5) - 1.5).abs() < 1e-6);
    assert!((c.condition_dispersion_factor(0.0) - 2.0).abs() < 1e-6);
    assert!((c.condition_damage_factor(1.0) - 1.0).abs() < 1e-6);
    assert!((c.condition_damage_factor(0.0) - 0.5).abs() < 1e-6);
    let mut neg = c;
    neg.fire_dispersion_condition_factor = -1.5;
    assert_eq!(neg.condition_dispersion_factor(0.0), 0.0, "clamped >= 0");

    // Damage scales with the worn condition.
    let mut m = ShotManager::new(60);
    let slot = m.add_shooter_with(1, 0, None, 11, c);
    m.set_condition(slot, 0.0, 0).expect("set condition");
    match m.resolve_fire(slot, origin(), dir(), 0) {
        FireDecision::Fire { damage, .. } => {
            assert!((damage - SHOT_DAMAGE * 0.5).abs() < 1e-4, "damage {damage}");
        }
        _ => panic!("expected fire"),
    }
    // Wear is applied before the shot: 1.0 - 0.5 = 0.5.
    let mut wear = c;
    wear.condition_shot_dec = 0.5;
    let mut m2 = ShotManager::new(60);
    let s2 = m2.add_shooter_with(1, 0, None, 12, wear);
    assert!(matches!(
        m2.resolve_fire(s2, origin(), dir(), 0),
        FireDecision::Fire { .. }
    ));
    assert!((m2.shooters[0].condition - 0.5).abs() < 1e-6);

    // A wider worn cone produces directions outside the base cone.
    let mut wide = c;
    wide.fire_dispersion_condition_factor = 2.0;
    wide.damage_condition_factor = 0.0;
    let mut m3 = ShotManager::new(60);
    let s3 = m3.add_shooter_with(1, 0, None, 13, wide);
    m3.set_condition(s3, 0.0, 0).expect("set condition");
    let base_cos = 0.6f32.to_radians().cos();
    let wide_cos = 1.8f32.to_radians().cos();
    let mut outside_base = 0;
    for tick in 0..200u64 {
        if let FireDecision::Fire { direction, .. } = m3.resolve_fire(s3, origin(), dir(), tick) {
            let dot = direction.dot(dir());
            assert!(dot >= wide_cos - 1e-4, "outside worn cone: {dot}");
            if dot < base_cos {
                outside_base += 1;
            }
        }
    }
    assert!(outside_base > 5, "worn cone must be wider: {outside_base}");
}

#[test]
fn repair_and_set_condition() {
    let mut m = ShotManager::new(60);
    let slot = m.add_shooter_with(1, 0, None, 5, ShotWeaponConfig::new(60));
    assert_eq!(m.set_condition(slot, 0.3, 10), Ok(0.3));
    assert_eq!(m.stats.repairs, 0, "lowering is not a repair");
    assert_eq!(m.stats.condition_restored, 0.0);
    assert!(matches!(
        m.events().last(),
        Some(ShotEvent::ConditionChanged {
            condition_before,
            condition_after,
            ..
        }) if (*condition_before - 1.0).abs() < 1e-6 && (*condition_after - 0.3).abs() < 1e-6
    ));
    // Full repair to 1.0.
    assert_eq!(m.repair(slot, 11), Ok(1.0));
    assert_eq!(m.stats.repairs, 1);
    assert!((m.stats.condition_restored - 0.7).abs() < 1e-5);
    assert_eq!(m.repair(slot, 12), Err(ShotRepairError::NothingToRepair));
    let events = m.events().len();
    assert_eq!(m.set_condition(slot, 1.0, 13), Ok(1.0));
    assert_eq!(m.events().len(), events, "no-op set_condition emits nothing");
    // Validation and clamping.
    assert_eq!(
        m.set_condition(slot, f32::NAN, 14),
        Err(ShotRepairError::BadCondition)
    );
    assert_eq!(
        m.set_condition(slot, f32::INFINITY, 14),
        Err(ShotRepairError::BadCondition)
    );
    assert_eq!(m.set_condition(slot, 99.0, 14), Ok(1.0));
    assert_eq!(m.set_condition(slot, -5.0, 15), Ok(0.0));
    assert_eq!(
        m.set_condition(77, 0.5, 16),
        Err(ShotRepairError::UnknownShooter)
    );
    assert_eq!(m.repair(77, 16), Err(ShotRepairError::UnknownShooter));
    // A repair does not clear a jam (xray parity: a reload clears it).
    m.shooters[0].misfire = true;
    assert_eq!(m.repair(slot, 17), Ok(1.0));
    assert!(m.shooters[0].misfire, "repair keeps the jam");
    // Limited repair cap.
    let mut lim = ShotWeaponConfig::new(60);
    lim.repair_type = ShotRepairType::Limited;
    lim.condition_repair_cap = 0.8;
    let s2 = m.add_shooter_with(2, 0, None, 6, lim);
    m.set_condition(s2, 0.3, 20).expect("set condition");
    assert_eq!(m.repair(s2, 21), Ok(0.8));
    assert_eq!(m.set_condition(s2, 0.95, 22), Ok(0.8), "clamped to the cap");
    assert_eq!(m.repair(s2, 23), Err(ShotRepairError::NothingToRepair));
    // Not repairable.
    let mut none = ShotWeaponConfig::new(60);
    none.repair_type = ShotRepairType::None;
    let s3 = m.add_shooter_with(3, 0, None, 7, none);
    assert_eq!(m.repair(s3, 24), Err(ShotRepairError::NotRepairable));
    assert_eq!(
        m.set_condition(s3, 0.5, 24),
        Err(ShotRepairError::NotRepairable)
    );
    let mut off = ShotWeaponConfig::new(60);
    off.use_condition = false;
    let s4 = m.add_shooter_with(4, 0, None, 8, off);
    assert_eq!(m.repair(s4, 25), Err(ShotRepairError::NotRepairable));
    assert_eq!(
        m.set_condition(s4, 0.5, 25),
        Err(ShotRepairError::NotRepairable)
    );
}

#[test]
fn weapon_core_is_zero_cost_without_commands() {
    let mut m = ShotManager::new(60);
    assert!(!m.active());
    let mut cfg = gw_wear_config();
    cfg.misfire_start_prob = 0.0;
    cfg.misfire_end_prob = 0.0;
    let slot = m.add_shooter_with(1, 0, None, 30, cfg);
    assert!(matches!(
        m.resolve_fire(slot, origin(), dir(), 0),
        FireDecision::Fire { .. }
    ));
    m.set_condition(slot, 0.2, 0).expect("set condition");
    m.shooters[0].misfire = true;
    assert!(!m.active(), "worn/jammed weapon is not tick work");
    assert!(m.dirty());
    // A running reload is tick work again.
    m.shooters[0].misfire = false;
    assert!(m.resolve_reload(slot, 1));
    assert!(m.active());
    m.advance_reloads(1_000_000);
    assert!(!m.active());
    if !level_available() {
        return;
    }
    // World without shot commands: the shot phase never runs.
    let config = shots_config(8);
    let mut sim = WorldSim::new(&config).expect("world sim must build");
    let slot = sim.add_shooter_with(7, 0, None, 31, gw_wear_config());
    sim.set_weapon_condition(slot, 0.2).expect("set condition");
    sim.shots.shooters[0].misfire = true;
    sim.clear_shot_events();
    for _ in 0..10 {
        sim.tick();
    }
    assert_eq!(sim.shots().stats.phase_ticks, 0, "shot phase must not run");
    assert_eq!(sim.shots().stats.processed, 0);
    assert!(sim.shot_events().is_empty());
}

#[test]
fn microbench_weapon_core_cost() {
    // 1) Default (wear/misfire off): the legacy fire path.
    const N: u64 = 20_000;
    let mut m = ShotManager::new(60);
    let mut cfg = ShotWeaponConfig::new(60);
    cfg.interval_ticks = 1;
    cfg.magazine_cap = N as u32 + 1;
    cfg.reserve_cap = 0;
    let slot = m.add_shooter_with(1, 0, None, 99, cfg);
    let start = Instant::now();
    for tick in 0..N {
        assert!(matches!(
            m.resolve_fire(slot, origin(), dir(), tick),
            FireDecision::Fire { .. }
        ));
        m.clear_events();
    }
    let ns_default = start.elapsed().as_nanos() as u64 / N;
    // 2) Wear + misfire enabled (GW numbers, worn into the misfire range).
    let mut m2 = ShotManager::new(60);
    let mut gw = gw_wear_config();
    gw.magazine_cap = N as u32 + 1;
    gw.condition_shot_dec = 0.0;
    let s2 = m2.add_shooter_with(1, 0, None, 99, gw);
    m2.set_condition(s2, 0.2, 0).expect("set condition");
    let mut fires = 0u64;
    let mut misfires = 0u64;
    let start = Instant::now();
    for tick in 0..N {
        match m2.resolve_fire(s2, origin(), dir(), tick) {
            FireDecision::Fire { .. } => fires += 1,
            FireDecision::Misfire => {
                misfires += 1;
                m2.shooters[0].misfire = false;
            }
            _ => panic!("unexpected decision"),
        }
        m2.clear_events();
    }
    let ns_worn = start.elapsed().as_nanos() as u64 / N;
    assert_eq!(fires + misfires, N);
    assert!(misfires > 0, "worn weapon must jam at 0.2 condition");
    eprintln!(
        "weapon core microbench: default {ns_default} ns/shot, wear+misfire {ns_worn} ns/shot ({misfires} jams in {N})"
    );
    assert!(ns_default < 5_000, "default fire too slow: {ns_default} ns");
    assert!(ns_worn < 5_000, "worn fire too slow: {ns_worn} ns");
}
