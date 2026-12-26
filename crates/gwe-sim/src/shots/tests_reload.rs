//! Tests of the tri-state reload state machine (`shots/reload.rs`), jam
//! clearing, reload cancellation and the wear/misfire/reload snapshot state
//! (`shots/world.rs`). Manager-level tests always run; `WorldSim` tests are
//! skipped when the game assets are not present (same as `shots/tests.rs`).

use std::time::Instant;

use gwe_physics::Vec3;
use gwe_world::snapshot::Writer;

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

fn stats_core(s: &ShotStats) -> ShotStats {
    let mut c = *s;
    c.phase_ticks = 0;
    c.phase_ns_sum = 0;
    c
}

fn origin() -> Vec3 {
    Vec3::new(0.0, 1.5, 0.0)
}

fn dir() -> Vec3 {
    Vec3::new(1.0, 0.0, 0.0)
}

/// Tri-state reload config: magazine 6, reserve 12, Start 10 / Mid 20 / End 30
/// ticks.
fn tri_state_config() -> ShotWeaponConfig {
    let mut c = ShotWeaponConfig::new(60);
    c.interval_ticks = 1;
    c.magazine_cap = 6;
    c.reserve_cap = 12;
    c.tri_state_reload = true;
    c.reload_start_ticks = 10;
    c.reload_mid_ticks = 20;
    c.reload_end_ticks = 30;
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
fn fire_n(m: &mut ShotManager, slot: u32, start_tick: u64, n: u32) {
    for k in 0..u64::from(n) {
        m.resolve_fire(slot, origin(), dir(), start_tick + k);
    }
}

#[test]
fn tri_state_reload_stages_and_events() {
    let mut m = ShotManager::new(60);
    let slot = m.add_shooter_with(1, 0, None, 21, tri_state_config());
    fire_n(&mut m, slot, 0, 3);
    assert_eq!(m.shooters[0].magazine, 3);
    m.clear_events();
    // Reload at tick 100: Start 10 + 3 x Mid 20 + End 30 = 100 ticks.
    assert!(m.resolve_reload(slot, 100));
    assert_eq!(m.shooters[0].reload_end_tick, 200);
    assert_eq!(m.shooters[0].reload_stage, ShotReloadStage::Start);
    assert_eq!(m.shooters[0].reload_stage_end_tick, 110);
    assert_eq!(m.shooters[0].reload_rounds_left, 3);
    assert!(m.active());
    assert_eq!(m.stats.reloads_started, 1);
    assert_eq!(m.stats.reload_stages, 1);
    assert_eq!(m.reload_stage(slot), Some(ShotReloadStage::Start));
    // Nothing happens before the Start stage ends.
    m.advance_reloads(109);
    assert_eq!(m.shooters[0].reload_stage, ShotReloadStage::Start);
    assert_eq!(m.shooters[0].magazine, 3);
    // Start -> Mid.
    m.advance_reloads(110);
    assert_eq!(m.shooters[0].reload_stage, ShotReloadStage::Mid);
    assert_eq!(m.shooters[0].reload_stage_end_tick, 130);
    assert_eq!(m.shooters[0].reload_end_tick, 200);
    assert_eq!(m.shooters[0].magazine, 3, "no round fed during Start");
    // Mid #1.
    m.advance_reloads(130);
    assert_eq!(m.shooters[0].magazine, 4);
    assert_eq!(m.shooters[0].reserve, 11);
    assert_eq!(m.shooters[0].reload_rounds_left, 2);
    assert_eq!(m.shooters[0].reload_stage, ShotReloadStage::Mid);
    assert_eq!(m.shooters[0].reload_stage_end_tick, 150);
    assert_eq!(m.shooters[0].reload_end_tick, 200);
    // Mid #2.
    m.advance_reloads(150);
    assert_eq!(m.shooters[0].magazine, 5);
    assert_eq!(m.shooters[0].reserve, 10);
    assert_eq!(m.shooters[0].reload_rounds_left, 1);
    assert_eq!(m.shooters[0].reload_stage, ShotReloadStage::Mid);
    assert_eq!(m.shooters[0].reload_stage_end_tick, 170);
    // Mid #3 -> End (magazine full).
    m.advance_reloads(170);
    assert_eq!(m.shooters[0].magazine, 6);
    assert_eq!(m.shooters[0].reserve, 9);
    assert_eq!(m.shooters[0].reload_rounds_left, 0);
    assert_eq!(m.shooters[0].reload_stage, ShotReloadStage::End);
    assert_eq!(m.shooters[0].reload_stage_end_tick, 200);
    assert_eq!(m.shooters[0].reload_end_tick, 200);
    m.advance_reloads(199);
    assert!(m.active(), "End stage still running");
    // End -> Reloaded.
    m.advance_reloads(200);
    assert_eq!(m.shooters[0].magazine, 6);
    assert_eq!(m.shooters[0].reserve, 9);
    assert_eq!(m.shooters[0].reload_stage, ShotReloadStage::None);
    assert_eq!(m.shooters[0].reload_end_tick, NO_TICK);
    assert!(!m.active());
    assert_eq!(m.stats.reloads_done, 1);
    assert_eq!(m.stats.reload_stages, 5);
    let stages: Vec<ShotReloadStage> = m
        .events()
        .iter()
        .filter_map(|e| match e {
            ShotEvent::ReloadStage { stage, .. } => Some(*stage),
            _ => None,
        })
        .collect();
    assert_eq!(
        stages,
        vec![
            ShotReloadStage::Start,
            ShotReloadStage::Mid,
            ShotReloadStage::Mid,
            ShotReloadStage::Mid,
            ShotReloadStage::End,
        ]
    );
    assert!(matches!(
        m.events().first(),
        Some(ShotEvent::ReloadStarted {
            reload_end_tick: 200,
            ..
        })
    ));
    assert!(matches!(
        m.events().last(),
        Some(ShotEvent::Reloaded {
            magazine: 6,
            reserve: 9,
            ..
        })
    ));
}

#[test]
fn tri_state_reload_catch_up_and_reserve_shortage() {
    // A single far-future advance completes every stage in order.
    let mut m = ShotManager::new(60);
    let slot = m.add_shooter_with(1, 0, None, 22, tri_state_config());
    fire_n(&mut m, slot, 0, 3);
    m.clear_events();
    assert!(m.resolve_reload(slot, 100));
    m.advance_reloads(10_000);
    assert_eq!(m.shooters[0].magazine, 6);
    assert_eq!(m.shooters[0].reserve, 9);
    assert_eq!(m.shooters[0].reload_stage, ShotReloadStage::None);
    assert_eq!(m.shooters[0].reload_end_tick, NO_TICK);
    assert!(!m.active());
    assert_eq!(m.stats.reloads_done, 1);
    assert_eq!(m.stats.reload_stages, 5);
    assert!(matches!(
        m.events().last(),
        Some(ShotEvent::Reloaded {
            magazine: 6,
            reserve: 9,
            ..
        })
    ));
    // Reserve shortage: 6-round magazine, 2 rounds in reserve.
    let mut cfg = tri_state_config();
    cfg.reserve_cap = 2;
    let mut m2 = ShotManager::new(60);
    let s2 = m2.add_shooter_with(1, 0, None, 23, cfg);
    fire_n(&mut m2, s2, 0, 6);
    assert_eq!(m2.shooters[0].magazine, 0);
    m2.clear_events();
    // Need = min(6, 2) = 2: Start 10 + 2 x Mid 20 + End 30 = 80 ticks.
    assert!(m2.resolve_reload(s2, 100));
    assert_eq!(m2.shooters[0].reload_end_tick, 180);
    assert_eq!(m2.shooters[0].reload_rounds_left, 2);
    m2.advance_reloads(180);
    assert_eq!(m2.shooters[0].magazine, 2);
    assert_eq!(m2.shooters[0].reserve, 0);
    assert!(!m2.active());
    let mids = m2
        .events()
        .iter()
        .filter(|e| {
            matches!(
                e,
                ShotEvent::ReloadStage {
                    stage: ShotReloadStage::Mid,
                    ..
                }
            )
        })
        .count();
    assert_eq!(mids, 2, "one Mid per fed round");
}

#[test]
fn tri_state_reload_fire_interrupt_and_reject() {
    let mut m = ShotManager::new(60);
    let slot = m.add_shooter_with(1, 0, None, 24, tri_state_config());
    fire_n(&mut m, slot, 0, 3);
    m.clear_events();
    assert!(m.resolve_reload(slot, 100));
    // Fire during Start is rejected (xray ignores fire in eSubstateReloadBegin).
    assert!(matches!(
        m.resolve_fire(slot, origin(), dir(), 105),
        FireDecision::Rejected
    ));
    assert!(matches!(
        m.events().last(),
        Some(ShotEvent::Rejected {
            reason: ShotReject::Reloading,
            ..
        })
    ));
    assert_eq!(m.stats.rejected, 1);
    // Enter Mid at tick 110.
    m.advance_reloads(110);
    assert_eq!(m.shooters[0].reload_stage, ShotReloadStage::Mid);
    let rejected_before = m.stats.rejected;
    let rng = m.shooters[0].rng;
    let next_fire = m.shooters[0].next_fire_tick;
    // Fire at tick 115 closes the weapon: one round fed, End stage starts.
    assert!(matches!(
        m.resolve_fire(slot, origin(), dir(), 115),
        FireDecision::Interrupted
    ));
    assert_eq!(m.shooters[0].magazine, 4, "current round fed");
    assert_eq!(m.shooters[0].reserve, 11);
    assert_eq!(m.shooters[0].reload_rounds_left, 2);
    assert_eq!(m.shooters[0].reload_stage, ShotReloadStage::End);
    assert_eq!(m.shooters[0].reload_stage_end_tick, 145);
    assert_eq!(m.shooters[0].reload_end_tick, 145);
    assert_eq!(
        m.stats.rejected, rejected_before,
        "interrupt is not a reject"
    );
    assert_eq!(m.shooters[0].rng, rng, "interrupt draws no RNG");
    assert_eq!(m.shooters[0].next_fire_tick, next_fire, "no cooldown spent");
    assert!(matches!(
        m.events().last(),
        Some(ShotEvent::ReloadStage {
            stage: ShotReloadStage::End,
            reload_end_tick: 145,
            ..
        })
    ));
    // Fire during End is rejected.
    assert!(matches!(
        m.resolve_fire(slot, origin(), dir(), 120),
        FireDecision::Rejected
    ));
    m.advance_reloads(144);
    assert_eq!(m.shooters[0].reload_stage, ShotReloadStage::End);
    m.advance_reloads(145);
    assert_eq!(m.shooters[0].reload_stage, ShotReloadStage::None);
    assert_eq!(m.shooters[0].magazine, 4);
    assert_eq!(m.shooters[0].reserve, 11);
    assert!(!m.active());
    assert!(matches!(
        m.events().last(),
        Some(ShotEvent::Reloaded {
            magazine: 4,
            reserve: 11,
            ..
        })
    ));
}

#[test]
fn reload_cancel_and_jam_clear() {
    // Cancel a tri-state reload mid-way: fed rounds stay.
    let mut m = ShotManager::new(60);
    let slot = m.add_shooter_with(1, 0, None, 25, tri_state_config());
    fire_n(&mut m, slot, 0, 4);
    assert!(m.resolve_reload(slot, 100));
    m.advance_reloads(110); // Start -> Mid
    m.advance_reloads(130); // Mid #1: one round fed
    assert_eq!(m.shooters[0].magazine, 3);
    m.clear_events();
    assert!(m.resolve_cancel_reload(slot, 135));
    assert_eq!(m.shooters[0].reload_stage, ShotReloadStage::None);
    assert_eq!(m.shooters[0].reload_end_tick, NO_TICK);
    assert_eq!(m.shooters[0].magazine, 3, "fed round stays");
    assert_eq!(m.shooters[0].reserve, 11);
    assert!(!m.active());
    assert_eq!(m.stats.reloads_cancelled, 1);
    assert!(matches!(
        m.events().last(),
        Some(ShotEvent::ReloadCancelled {
            stage: ShotReloadStage::Mid,
            magazine: 3,
            reserve: 11,
            ..
        })
    ));
    assert!(!m.resolve_cancel_reload(slot, 136));
    assert!(matches!(
        m.events().last(),
        Some(ShotEvent::Rejected {
            reason: ShotReject::NotReloading,
            ..
        })
    ));
    assert!(!m.resolve_cancel_reload(99, 137));
    assert!(matches!(
        m.events().last(),
        Some(ShotEvent::Rejected {
            reason: ShotReject::UnknownShooter,
            ..
        })
    ));

    // Jam clear: a jammed weapon with rounds left only clears the jam.
    let mut m2 = ShotManager::new(60);
    let s2 = m2.add_shooter_with(1, 0, None, 26, half_misfire_config());
    let mut jammed = false;
    for tick in 0..64u64 {
        if matches!(
            m2.resolve_fire(s2, origin(), dir(), tick),
            FireDecision::Misfire
        ) {
            jammed = true;
            break;
        }
    }
    assert!(jammed);
    let mag = m2.shooters[0].magazine;
    let res = m2.shooters[0].reserve;
    m2.clear_events();
    let reloads_started = m2.stats.reloads_started;
    assert!(m2.resolve_reload(s2, 1000));
    assert!(m2.shooters[0].reload_clear_jam);
    assert_eq!(m2.shooters[0].reload_end_tick, 1120, "single reload_ticks timer");
    assert_eq!(m2.shooters[0].reload_stage, ShotReloadStage::Mid);
    assert_eq!(
        m2.stats.reloads_started, reloads_started,
        "jam clear is not a reload"
    );
    m2.advance_reloads(1119);
    assert!(m2.shooters[0].misfire, "jam still pending");
    m2.advance_reloads(1120);
    assert!(!m2.shooters[0].misfire, "jam cleared");
    assert_eq!(m2.shooters[0].magazine, mag);
    assert_eq!(m2.shooters[0].reserve, res);
    assert_eq!(m2.stats.jams_cleared, 1);
    assert_eq!(m2.stats.reloads_done, 0);
    assert!(!m2.active());
    assert!(matches!(
        m2.events().last(),
        Some(ShotEvent::JamCleared { .. })
    ));
    // Cancelling a jam clear keeps the jam.
    m2.shooters[0].misfire = true;
    assert!(m2.resolve_reload(s2, 2000));
    assert!(m2.resolve_cancel_reload(s2, 2010));
    assert!(m2.shooters[0].misfire, "cancelled jam clear keeps the jam");
    // A jammed weapon with an empty magazine reloads and clears the jam.
    m2.shooters[0].magazine = 0;
    m2.shooters[0].reserve = 10;
    m2.shooters[0].misfire = true;
    m2.clear_events();
    assert!(m2.resolve_reload(s2, 3000));
    assert!(!m2.shooters[0].reload_clear_jam);
    m2.advance_reloads(3120);
    assert!(!m2.shooters[0].misfire);
    assert_eq!(m2.shooters[0].magazine, 10);
    assert_eq!(m2.shooters[0].reserve, 0);
    assert!(matches!(m2.events().last(), Some(ShotEvent::Reloaded { .. })));
}

#[test]
fn weapon_state_snapshot_roundtrip_and_v1_compat() {
    if !level_available() {
        return;
    }
    let config = shots_config(8);
    let mut a = WorldSim::new(&config).expect("world sim must build");
    let mut cfg = ShotWeaponConfig::new(60);
    cfg.interval_ticks = 1;
    cfg.magazine_cap = 200;
    cfg.reserve_cap = 400;
    cfg.reload_ticks = 10;
    cfg.condition_shot_dec = 0.0008;
    cfg.fire_dispersion_condition_factor = 0.001;
    cfg.misfire_start_condition = 0.7;
    cfg.misfire_start_prob = 0.007;
    cfg.misfire_end_condition = 0.05;
    cfg.misfire_end_prob = 0.11;
    cfg.tri_state_reload = true;
    cfg.reload_start_ticks = 10;
    cfg.reload_mid_ticks = 20;
    cfg.reload_end_ticks = 30;
    let s0 = a.add_shooter_with(11, 0, None, 1234, cfg);
    let _s1 = a.add_shooter_with(22, 1, None, 5678, half_misfire_config());
    // Fire, wear, jam and start a jam-clearing reload.
    for tick in 0..8u64 {
        if tick % 2 == 0 {
            a.queue_fire(s0, [0.0, 50.0, 0.0], [0.0, 1.0, 0.0]);
        }
        a.tick();
        a.clear_shot_events();
    }
    a.set_weapon_condition(s0, 0.42).expect("set condition");
    a.shots.shooters[0].misfire = true;
    a.shots.shooters[1].condition = 0.0;
    a.tick();
    a.queue_reload(s0);
    a.tick(); // reload starts at tick 10, ends at tick 20
    for _ in 0..3 {
        a.tick();
    }
    assert_eq!(a.shots().shooters[0].reload_stage, ShotReloadStage::Mid);
    assert!(a.shots().shooters[0].reload_clear_jam);
    assert!(a.shots().shooters[0].misfire);
    let bytes = a.save_snapshot().expect("save_snapshot");
    let parsed = gwe_world::snapshot::parse_container(&bytes).expect("valid container");
    assert_eq!(parsed.section_count(), 10);
    let mut b = WorldSim::from_snapshot(&config, &bytes).expect("from_snapshot");
    assert_eq!(b.shots().shooters, a.shots().shooters);
    assert_eq!(stats_core(&b.shots().stats), stats_core(&a.shots().stats));
    assert_eq!(b.shots().shooters[0].condition, 0.42);
    assert!(b.shots().shooters[0].misfire);
    assert!(b.shots().shooters[0].reload_clear_jam);
    assert_eq!(b.shots().shooters[1].condition, 0.0);
    // Continuation stays identical (the jam clears at the same tick).
    for _ in 0..40 {
        a.tick();
        b.tick();
        a.clear_shot_events();
        b.clear_shot_events();
    }
    assert_eq!(b.shots().shooters, a.shots().shooters);
    assert_eq!(stats_core(&b.shots().stats), stats_core(&a.shots().stats));
    assert!(!a.shots().shooters[0].misfire, "jam cleared after restore");

    // A version 1 payload (previous build, no wear/misfire/reload-stage
    // fields) loads with defaults and a legacy reload in progress.
    let mut w = Writer::with_capacity(256);
    w.u32(1); // version
    w.u32(60); // hz
    w.u32(1); // shooters
    w.u64(11);
    w.u32(0);
    w.u32(NO_ACTOR);
    w.u32(10); // magazine
    w.u32(50); // reserve
    w.f32(SHOT_DAMAGE);
    w.f32(SHOT_RANGE);
    w.u64(6);
    w.u64(120);
    w.f32(SHOT_SPREAD_DEG);
    w.f32(SHOT_RECOIL_STEP_DEG);
    w.f32(SHOT_RECOIL_MAX_DEG);
    w.u32(SHOT_MAGAZINE);
    w.u32(SHOT_RESERVE);
    w.u64(0x1234_5678);
    w.u64(0);
    w.u64(200); // legacy reload in progress until tick 200
    w.f32(0.0);
    w.u64(0);
    w.u32(5);
    w.u32(1);
    w.u64(7); // next_bullet_id
    w.u64(3); // commands
    w.u64(3); // processed
    w.u64(5); // shots
    w.u64(1); // hits
    w.u64(2); // misses
    w.u64(2); // level_impacts
    w.f64(40.0); // damage_total
    w.u64(0); // kills
    w.u64(0); // dry_fires
    w.u64(1); // reloads_started
    w.u64(0); // reloads_done
    w.u64(0); // rejected
    w.u64(0); // cooldown_rejects
    w.u64(0); // bullets_evicted
    w.u64(0); // events_dropped
    w.u64(0); // queue_dropped
    w.u64(4); // phase_ticks
    w.u64(100); // phase_ns_sum
    let v1 = w.finish();
    let mut c = WorldSim::new(&config).expect("world sim must build");
    c.restore_shots_section(Some(&v1)).expect("v1 payload loads");
    let s = &c.shots().shooters[0];
    assert_eq!(s.condition, 1.0);
    assert!(!s.misfire);
    assert_eq!(s.misfires, 0);
    assert_eq!(s.reload_stage, ShotReloadStage::Mid);
    assert_eq!(s.reload_stage_end_tick, 200);
    assert_eq!(s.reload_rounds_left, 0);
    assert!(!s.reload_clear_jam);
    let d = ShotWeaponConfig::new(60);
    assert_eq!(s.config.condition_shot_dec, d.condition_shot_dec);
    assert_eq!(s.config.misfire_start_condition, d.misfire_start_condition);
    assert_eq!(s.config.repair_type, d.repair_type);
    assert_eq!(s.config.tri_state_reload, d.tri_state_reload);
    assert_eq!(s.config.reload_mid_ticks, d.reload_mid_ticks);
    let st = c.shots().stats;
    assert_eq!(st.misfires, 0);
    assert_eq!(st.repairs, 0);
    assert_eq!(st.condition_restored, 0.0);
    assert_eq!(st.shots, 5);
    assert!(c.shots().active(), "legacy reload still running");
    c.shots.advance_reloads(200);
    assert_eq!(c.shots().shooters[0].magazine, 30);
    assert_eq!(c.shots().shooters[0].reserve, 30);
    assert!(!c.shots().active());
}

#[test]
fn snapshot_rejects_invalid_weapon_state() {
    if !level_available() {
        return;
    }
    let config = shots_config(8);
    let mut sim = WorldSim::new(&config).expect("world sim must build");
    // Builds a v2 payload with one shooter and the given extension fields.
    let build = |condition: f32,
                 stage: u8,
                 end_tick: u64,
                 stage_end_tick: u64,
                 rounds_left: u32|
     -> Vec<u8> {
        let mut w = Writer::with_capacity(256);
        w.u32(SHOTS_SECTION_VERSION);
        w.u32(60);
        w.u32(1);
        w.u64(1);
        w.u32(0);
        w.u32(NO_ACTOR);
        w.u32(10);
        w.u32(50);
        w.f32(SHOT_DAMAGE);
        w.f32(SHOT_RANGE);
        w.u64(6);
        w.u64(120);
        w.f32(SHOT_SPREAD_DEG);
        w.f32(SHOT_RECOIL_STEP_DEG);
        w.f32(SHOT_RECOIL_MAX_DEG);
        w.u32(SHOT_MAGAZINE);
        w.u32(SHOT_RESERVE);
        w.u64(1);
        w.u64(0);
        w.u64(end_tick);
        w.f32(0.0);
        w.u64(0);
        w.u32(0);
        w.u32(0);
        // v2 extension.
        w.f32(condition);
        w.bool(false);
        w.u32(0);
        w.u8(stage);
        w.u64(stage_end_tick);
        w.u32(rounds_left);
        w.bool(false);
        for _ in 0..8 {
            w.f32(0.0); // condition_shot_dec .. misfire_end_prob
        }
        w.bool(true); // use_condition
        w.u8(0); // repair_type Full
        w.f32(1.0); // condition_repair_cap
        w.bool(false); // tri_state_reload
        w.u64(30);
        w.u64(30);
        w.u64(60);
        w.u64(1); // next_bullet_id
        for _ in 0..18 {
            w.u64(0); // base stats
        }
        for _ in 0..6 {
            w.u64(0); // wear counters
        }
        w.f32(0.0); // condition_restored
        w.finish()
    };
    // Sanity: the valid payload loads.
    sim.restore_shots_section(Some(&build(0.5, 0, NO_TICK, 0, 0)))
        .expect("valid payload");
    let err = sim
        .restore_shots_section(Some(&build(f32::NAN, 0, NO_TICK, 0, 0)))
        .expect_err("NaN condition");
    assert!(err.contains("condition"), "{err}");
    let err = sim
        .restore_shots_section(Some(&build(1.5, 0, NO_TICK, 0, 0)))
        .expect_err("out-of-range condition");
    assert!(err.contains("condition"), "{err}");
    let err = sim
        .restore_shots_section(Some(&build(1.0, 9, NO_TICK, 0, 0)))
        .expect_err("unknown stage");
    assert!(err.contains("reload stage"), "{err}");
    let err = sim
        .restore_shots_section(Some(&build(1.0, 2, NO_TICK, 0, 0)))
        .expect_err("stage without reload");
    assert!(err.contains("inconsistent"), "{err}");
    let err = sim
        .restore_shots_section(Some(&build(1.0, 2, 100, 101, 0)))
        .expect_err("stage end after reload end");
    assert!(err.contains("reload stage ends"), "{err}");
    let err = sim
        .restore_shots_section(Some(&build(1.0, 2, 100, 100, 99)))
        .expect_err("more rounds than the magazine");
    assert!(err.contains("reloads 99 rounds"), "{err}");
}

#[test]
fn microbench_tri_state_reload_tick() {
    // 30-round tri-state reload with 1-tick Mid stages: one stage per tick.
    let mut m = ShotManager::new(60);
    let mut tri = tri_state_config();
    tri.magazine_cap = 30;
    tri.reserve_cap = 30;
    tri.reload_mid_ticks = 1;
    let slot = m.add_shooter_with(1, 0, None, 5, tri);
    fire_n(&mut m, slot, 0, 29);
    assert_eq!(m.shooters[0].magazine, 1);
    assert!(m.resolve_reload(slot, 30));
    let start = Instant::now();
    let mut ticks = 0u64;
    let mut tick = 30u64;
    while m.active() && ticks < 10_000 {
        tick += 1;
        ticks += 1;
        m.advance_reloads(tick);
        m.clear_events();
    }
    let ns_tick = start.elapsed().as_nanos() as u64 / ticks.max(1);
    assert_eq!(m.shooters[0].magazine, 30);
    assert_eq!(m.shooters[0].reserve, 1);
    assert_eq!(m.stats.reloads_done, 1);
    assert_eq!(m.stats.reload_stages, 31, "Start + 29 Mid + End");
    eprintln!(
        "tri-state reload microbench: {ns_tick} ns/tick over {ticks} ticks (30-round magazine, 1-tick Mid)"
    );
    assert!(ns_tick < 5_000, "reload tick too slow: {ns_tick} ns");
}
