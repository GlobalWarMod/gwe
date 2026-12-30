//! Unit tests of the local weapon app (`weapon_app`): config mapping from
//! the real GW item configs, section validation, flag-absent zero work,
//! fire/reload state machine, hitscan against a real Rapier test world and
//! the muzzle fallback / viewmodel muzzle bone.

use std::path::Path;

use gwe_items::ItemRegistry;
use gwe_physics::math::Vec3 as PVec3;
use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld};
use gwe_physics_rapier::RapierPhysicsWorld;
use gwe_render::{ImpactFx, MuzzleFlash, Tracer};

use super::config::{
    config_from_registry, resolve_viewmodel_model, rpm_to_interval_ticks, WeaponError,
    WEAPON_HZ,
};
use super::*;
use crate::viewmodel_app::ViewModelApp;

const ROOT: &str = r"D:\Games\GlobalWarRust";

fn has_configs() -> bool {
    Path::new(ROOT).join("gamedata/configs/weapons").is_dir()
}

fn load_registry() -> Option<ItemRegistry> {
    if !has_configs() {
        eprintln!("skip: no test root {ROOT}");
        return None;
    }
    Some(ItemRegistry::load(Path::new(ROOT)))
}

/// Recording FX sink (no GPU): keeps the spawned records.
#[derive(Default)]
struct RecordingFx {
    advances: usize,
    flashes: Vec<MuzzleFlash>,
    shot_modes: Vec<bool>,
    tracers: Vec<Tracer>,
    impacts: Vec<ImpactFx>,
}

impl WeaponFxSink for RecordingFx {
    fn advance(&mut self, _dt: f32) {
        self.advances += 1;
    }

    fn muzzle_flash(&mut self, _tick: u64, flash: MuzzleFlash) -> bool {
        self.flashes.push(flash);
        true
    }

    fn defer_shot(&mut self, _tick: u64, _position: [f32; 3], _seed: u32, suppressed: bool) -> bool {
        self.shot_modes.push(suppressed);
        true
    }

    fn tracer(&mut self, _tick: u64, tracer: Tracer) -> bool {
        self.tracers.push(tracer);
        true
    }

    fn impact(&mut self, _tick: u64, impact: ImpactFx) -> bool {
        self.impacts.push(impact);
        true
    }
}

fn aim_down_range() -> WeaponAim {
    WeaponAim {
        origin: [0.0, 1.6, 0.0],
        direction: [0.0, 0.0, -1.0],
    }
}

fn step_frames(
    app: &mut WeaponApp,
    physics: &RapierPhysicsWorld,
    fx: &mut RecordingFx,
    frames: usize,
    fire_every: Option<usize>,
    reload_at: Option<usize>,
) {
    let aim = aim_down_range();
    for i in 0..frames {
        let input = WeaponInput {
            aiming: false,
            fire: fire_every.map_or(false, |n| i % n == 0),
            reload: reload_at == Some(i),
        };
        app.update(
            1.0 / 60.0,
            input,
            aim,
            physics,
            None,
            None,
            fx,
            None,
        );
    }
}

#[test]
fn muzzle_flash_preserves_placement_and_tint_in_aim_and_suppressed_modes() {
    let origin = [1., 2., 3.];
    let direction = [0., 0., -1.];
    let hip = shot_flash(origin, direction, ShotClass::Unknown, false, false);
    assert_eq!(hip, MuzzleFlash::new(origin, direction));
    let ads = shot_flash(origin, direction, ShotClass::Unknown, true, false);
    let suppressed = shot_flash(origin, direction, ShotClass::Unknown, true, true);
    assert!(suppressed.size < ads.size && ads.size < hip.size);
    assert!(suppressed.life < ads.life && ads.life < hip.life);
    for flash in [ads, suppressed] {
        assert_eq!(flash.pos, hip.pos);
        assert_eq!(flash.direction, hip.direction);
        assert_eq!(flash.color, hip.color);
    }
}

#[test]
fn muzzle_flash_distinguishes_ammunition_classes_in_all_fire_modes() {
    let aim = aim_down_range();
    let flash = |sections: &[&str], aiming, suppressed| {
        let ammo: Vec<_> = sections.iter().map(|section| (*section).to_owned()).collect();
        shot_flash(aim.origin, aim.direction, ShotClass::from_ammo(&ammo), aiming, suppressed)
    };
    for (aiming, suppressed) in [(false, false), (true, false), (false, true), (true, true)] {
        let pistol = flash(&["ammo_9x18_fmj", "ammo_9x18_pmm"], aiming, suppressed);
        let rifle = flash(&["ammo_5.45x39_fmj"], aiming, suppressed);
        let heavy = flash(&["ammo_12.7x108"], aiming, suppressed);
        let baseline = flash(&[], aiming, suppressed);
        assert!(pistol.size < rifle.size && rifle.size < heavy.size);
        assert!(pistol.life < rifle.life && rifle.life < heavy.life);
        assert_eq!(heavy, baseline);
        assert_eq!(flash(&["ammo_9x18_fmj", "ammo_5.45x39_fmj"], aiming, suppressed), baseline);
        assert_eq!(flash(&["ammo_unknown"], aiming, suppressed), baseline);
    }
}

#[test]
fn weapon_audio_uses_inherited_local_samples() {
    let Some(registry) = load_registry() else { return };
    let pm = config::local_shot_samples(&registry, "wpn_pm_bas", false);
    let ak = config::local_shot_samples(&registry, "wpn_ak74_n", false);
    let heavy = config::local_shot_samples(&registry, "wpn_eft_ak50", false);
    assert!(!pm.is_empty() && !ak.is_empty() && !heavy.is_empty());
    assert_ne!(pm, ak);
    assert_ne!(ak, heavy);
    assert_eq!(
        config::local_sample_path(r"weapons\test\attack, 0.8, 0.1").as_deref(),
        Some("gamedata/sounds/weapons/test/attack.ogg"),
    );
    for path in ["../escape.wav", "/absolute.ogg", r"C:\sample.ogg", "unknown_alias"] {
        assert!(config::local_sample_path(path).is_none());
    }
}

#[test]
fn detachable_suppressor_changes_feedback_during_play() {
    let Some(registry) = load_registry() else { return };
    let cvars = crate::cvars_app::new_registry();
    let mut app = WeaponApp::from_section(&registry, "wpn_ak74_n", Some(ROOT), 0).unwrap();
    assert!(app.configure_suppressor(ROOT, "wpn_sil_nato", cvars.clone()).is_err());
    app.configure_suppressor(ROOT, "wpn_sil_atg", cvars.clone()).unwrap();
    assert_ne!(app.shot_samples()[0], app.shot_samples()[1]);
    let physics = RapierPhysicsWorld::new();
    let mut fx = RecordingFx::default();
    step_frames(&mut app, &physics, &mut fx, 20, Some(20), None);
    crate::cvars_app::lock(&cvars).set("weapon_suppressor_attached", "0").unwrap();
    step_frames(&mut app, &physics, &mut fx, 20, Some(20), None);
    crate::cvars_app::lock(&cvars).set("weapon_suppressor_attached", "1").unwrap();
    step_frames(&mut app, &physics, &mut fx, 20, Some(20), None);
    assert_eq!(fx.shot_modes, [true, false, true]);
    assert!(fx.flashes[0].size < fx.flashes[1].size);
    assert!(fx.flashes[0].life < fx.flashes[1].life);
    assert_eq!(fx.flashes[0].size, fx.flashes[2].size);
    assert_eq!(fx.flashes[0].life, fx.flashes[2].life);
}

#[test]
fn rpm_to_interval_ticks_at_60hz() {
    // 600 rpm = 0.1 s = 6 ticks; 650 -> 5.54 -> 6; 315 -> 11.43 -> 11;
    // 700 -> 5.14 -> 5; 200 -> 18.
    assert_eq!(rpm_to_interval_ticks(600.0, WEAPON_HZ), 6);
    assert_eq!(rpm_to_interval_ticks(650.0, WEAPON_HZ), 6);
    assert_eq!(rpm_to_interval_ticks(315.0, WEAPON_HZ), 11);
    assert_eq!(rpm_to_interval_ticks(700.0, WEAPON_HZ), 5);
    assert_eq!(rpm_to_interval_ticks(200.0, WEAPON_HZ), 18);
    // Extremely high rpm clamps to one tick; invalid rpm falls back to the
    // manager default (0.1 s = 6 ticks).
    assert_eq!(rpm_to_interval_ticks(1.0e9, WEAPON_HZ), 1);
    assert_eq!(rpm_to_interval_ticks(0.0, WEAPON_HZ), 6);
    assert_eq!(rpm_to_interval_ticks(-10.0, WEAPON_HZ), 6);
    assert_eq!(rpm_to_interval_ticks(f32::NAN, WEAPON_HZ), 6);
}

#[test]
fn real_ak74_and_pm_config_mapping() {
    let Some(registry) = load_registry() else {
        return;
    };
    // AK-74 (wpn_ak74_n): no hit_power -> manager default damage 20;
    // rpm 650 -> 6 ticks; 30 rounds, reserve 90; HUD sibling model exists.
    let ak = WeaponApp::from_section(&registry, "wpn_ak74_n", Some(ROOT), 0).expect("ak74");
    let s = ak.setup();
    assert_eq!(s.section, "wpn_ak74_n");
    assert_eq!(s.damage, 20.0);
    assert_eq!(s.rpm, 650.0);
    assert_eq!(s.magazine, 30);
    assert_eq!(s.reserve, 90);
    assert_eq!(s.fire_modes, vec![1, -1]);
    assert_eq!(
        s.ammo_class,
        vec!["ammo_5.45x39_fmj".to_string(), "ammo_5.45x39_ap".to_string()]
    );
    assert_eq!(
        s.viewmodel_model.as_deref(),
        Some("dynamics/weapons/wpn_bas/wpn_ak74_n/wpn_ak74_n_hud.ogf")
    );
    assert!(
        s.model_source.contains("_hud.ogf"),
        "hud sibling source: {}",
        s.model_source
    );
    let cfg = config_from_registry(&registry, "wpn_ak74_n", WEAPON_HZ).expect("cfg");
    assert_eq!(cfg.magazine_cap, 30);
    assert_eq!(cfg.reserve_cap, 90);
    assert_eq!(cfg.damage, 20.0);
    assert_eq!(cfg.interval_ticks, 6);
    assert_eq!(cfg.reload_ticks, 120);
    assert_eq!(cfg.range, 60.0);
    assert_eq!(ak.ammo(), (30, 90));
    let line = ak.summary_line();
    assert!(line.starts_with("weapon: section 'wpn_ak74_n'"), "{line}");
    assert!(line.contains("damage 20.00"), "{line}");
    assert!(line.contains("rpm 650"), "{line}");
    assert!(line.contains("mag 30 (reserve 90)"), "{line}");
    assert!(line.contains("wpn_ak74_n_hud.ogf"), "{line}");
    assert!(line.contains("source "), "{line}");

    // PM (wpn_pm_bas): 8 rounds, reserve 24, rpm 315 -> 11 ticks, visual
    // `wpn_pm_world.ogf` maps to the installed `wpn_pm_hud.ogf`.
    let pm = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 0).expect("pm");
    let s = pm.setup();
    assert_eq!(s.section, "wpn_pm_bas");
    assert_eq!(s.magazine, 8);
    assert_eq!(s.reserve, 24);
    assert_eq!(s.rpm, 315.0);
    assert_eq!(
        s.viewmodel_model.as_deref(),
        Some("dynamics/weapons/wpn_bas/wpn_pm_bas/wpn_pm_hud.ogf")
    );
    let cfg = config_from_registry(&registry, "wpn_pm_bas", WEAPON_HZ).expect("pm cfg");
    assert_eq!(cfg.magazine_cap, 8);
    assert_eq!(cfg.reserve_cap, 24);
    assert_eq!(cfg.interval_ticks, 11);
    assert_eq!(pm.ammo(), (8, 24));

    // M79 (wpn_m79): hit_power 0.95 -> damage 0.95; 1 round, reserve 3;
    // rpm 200 -> 18 ticks; its visual is `wpn_m79.ogf` (no `_world` suffix,
    // so the item visual is kept as-is).
    let m79 = WeaponApp::from_section(&registry, "wpn_m79", Some(ROOT), 0).expect("m79");
    let s = m79.setup();
    assert_eq!(s.damage, 0.95);
    assert_eq!(s.magazine, 1);
    assert_eq!(s.reserve, 3);
    assert_eq!(s.rpm, 200.0);
    assert_eq!(s.model_source, "item visual");
    assert_eq!(
        s.viewmodel_model.as_deref(),
        Some("dynamics/weapons/wpn_m79/wpn_m79.ogf")
    );
    let cfg = config_from_registry(&registry, "wpn_m79", WEAPON_HZ).expect("m79 cfg");
    assert_eq!(cfg.interval_ticks, 18);
}

#[test]
fn section_validation_rejects_unknown_and_non_weapons() {
    // Registry missing: the section cannot be resolved (unknown).
    let err = WeaponApp::from_flag(None, Some("wpn_ak74_n"), None, 0)
        .err()
        .expect("no registry");
    assert!(matches!(err, WeaponError::UnknownSection(_)), "{err}");
    let err = WeaponApp::from_flag(None, Some("   "), None, 0)
        .err()
        .expect("empty");
    assert!(matches!(err, WeaponError::EmptySection), "{err}");
    assert!(WeaponApp::from_flag(None, None, Some(r"Z:\no\such"), 0)
        .expect("flag absent is not an error")
        .is_none());

    let Some(registry) = load_registry() else {
        return;
    };
    let err = WeaponApp::from_section(&registry, "no_such_weapon_xyz", Some(ROOT), 0)
        .err()
        .expect("unknown section");
    assert!(matches!(err, WeaponError::UnknownSection(_)), "{err}");
    assert!(err.to_string().contains("not in the item registry"));
    let err = WeaponApp::from_section(&registry, "  ", Some(ROOT), 0)
        .err()
        .expect("empty");
    assert!(matches!(err, WeaponError::EmptySection), "{err}");
    // `bread` is an ordinary item, not a weapon.
    if registry.get("bread").is_some() {
        let err = WeaponApp::from_section(&registry, "bread", Some(ROOT), 0)
            .err()
            .expect("non-weapon");
        assert!(matches!(err, WeaponError::NotAWeapon { .. }), "{err}");
        assert!(err.to_string().contains("not a weapon"));
    }
    // Case-insensitive section lookup; surrounding spaces are trimmed.
    assert!(WeaponApp::from_section(&registry, "  WPN_AK74_N  ", Some(ROOT), 0).is_ok());
    // A weapon section whose magazine size is explicitly 0 is rejected.
    if registry.get("wpn_binoc").is_some() {
        let err = WeaponApp::from_section(&registry, "wpn_binoc", Some(ROOT), 0)
            .err()
            .expect("zero magazine");
        assert!(matches!(err, WeaponError::BadNumber { field: "ammo_mag_size", .. }), "{err}");
    }
}

#[test]
fn viewmodel_model_mapping_prefers_existing_hud_sibling() {
    // No root / no file: the item visual is kept.
    let (model, source) =
        resolve_viewmodel_model(None, Some(r"dynamics\weapons\wpn_bas\wpn_pm\wpn_pm_world.ogf"));
    assert_eq!(
        model.as_deref(),
        Some("dynamics/weapons/wpn_bas/wpn_pm/wpn_pm_world.ogf")
    );
    assert_eq!(source, "item visual");
    assert_eq!(resolve_viewmodel_model(None, None), (None, "none"));
    if has_configs() {
        // Real sibling exists under the test root.
        let (model, source) =
            resolve_viewmodel_model(Some(ROOT), Some(r"dynamics\weapons\wpn_bas\wpn_ak74_n\wpn_ak74_n_world.ogf"));
        assert_eq!(
            model.as_deref(),
            Some("dynamics/weapons/wpn_bas/wpn_ak74_n/wpn_ak74_n_hud.ogf")
        );
        assert!(source.contains("_hud.ogf"));
        // Non-`_world` visual stays as-is even with a root.
        let (model, source) = resolve_viewmodel_model(Some(ROOT), Some(r"dynamics\weapons\wpn_m79\wpn_m79.ogf"));
        assert_eq!(
            model.as_deref(),
            Some("dynamics/weapons/wpn_m79/wpn_m79.ogf")
        );
        assert_eq!(source, "item visual");
    }
}

#[test]
fn flag_absent_creates_no_shot_manager_and_no_fx() {
    // `--weapon` absent: `from_flag` returns `None` immediately without
    // touching the root or registry; no ShotManager is created and the FX
    // sink receives nothing.
    let registry = ItemRegistry::empty();
    let app = WeaponApp::from_flag(Some(&registry), None, Some(r"Z:\no\such\root"), 0)
        .expect("absent flag is Ok(None)");
    assert!(app.is_none());
    let mut fx = RecordingFx::default();
    if let Some(mut w) = app {
        w.update(1.0 / 60.0, WeaponInput::default(), aim_down_range(), &RapierPhysicsWorld::new(), None, None, &mut fx, None);
    }
    assert_eq!(fx.advances, 0);
    assert!(fx.flashes.is_empty() && fx.tracers.is_empty() && fx.impacts.is_empty());
}

#[test]
fn fire_decrements_ammo_and_spawns_fx_on_miss() {
    let Some(registry) = load_registry() else {
        return;
    };
    let mut app = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 0).expect("pm");
    let physics = RapierPhysicsWorld::new();
    let mut fx = RecordingFx::default();
    let aim = aim_down_range();

    // One Fire edge -> one shot command -> one shot on the next weapon tick.
    app.update(1.0 / 60.0, WeaponInput { aiming: false, fire: true, reload: false }, aim, &physics, None, None, &mut fx, None);
    assert_eq!(app.shots_fired(), 1);
    assert_eq!(app.ammo(), (7, 24));
    assert_eq!(app.manager().stats.shots, 1);
    assert_eq!(app.manager().stats.misses, 1);
    assert_eq!(app.manager().stats.level_impacts, 0);
    assert_eq!(fx.advances, 1);
    assert_eq!(fx.flashes.len(), 1);
    assert_eq!(fx.tracers.len(), 1);
    assert!(fx.impacts.is_empty(), "a miss spawns no impact billboard");
    // Muzzle flash uses the camera-offset fallback (no viewmodel muzzle):
    // origin + forward * 0.45 + right * 0.12 - up * 0.12.
    let flash = fx.flashes[0];
    assert!((flash.pos[0] - 0.12).abs() < 1.0e-4, "{:?}", flash.pos);
    assert!((flash.pos[1] - 1.48).abs() < 1.0e-4, "{:?}", flash.pos);
    assert!((flash.pos[2] + 0.45).abs() < 1.0e-4, "{:?}", flash.pos);
    assert_eq!(fx.tracers[0].start, flash.pos);
    // The tracer ends at the miss end point (eye + jittered dir * 60 m).
    let bullet = app.manager().latest_bullet().expect("bullet record");
    assert_eq!(bullet.kind, BulletKind::Miss);
    assert_eq!(bullet.damage, 0.0);
    assert_eq!(fx.tracers[0].end, bullet.end);
    let dz = bullet.end[2];
    let dx = bullet.end[0];
    let dy = bullet.end[1] - 1.6;
    assert!((dz + 60.0).abs() < 1.0, "range end z {dz}");
    assert!((dx * dx + dy * dy).sqrt() < 1.0, "spread within the 0.6 deg cone");

    // Second press before the cooldown elapsed: rejected, no ammo lost.
    app.update(1.0 / 60.0, WeaponInput { aiming: false, fire: true, reload: false }, aim, &physics, None, None, &mut fx, None);
    assert_eq!(app.shots_fired(), 1);
    assert_eq!(app.rejected(), 1);
    assert_eq!(app.ammo(), (7, 24));

    // Empty the remaining 7 rounds (PM interval 11 ticks -> wait 12 frames
    // between shots), then one more press is a dry fire.
    for _ in 0..7 {
        step_frames(&mut app, &physics, &mut fx, 12, None, None);
        app.update(
            1.0 / 60.0,
            WeaponInput { aiming: false, fire: true, reload: false },
            aim,
            &physics,
            None,
            None,
            &mut fx,
            None,
        );
    }
    assert_eq!(app.shots_fired(), 8);
    assert_eq!(app.ammo(), (0, 24));
    assert_eq!(app.manager().stats.shots, 8);
    step_frames(&mut app, &physics, &mut fx, 12, None, None);
    app.update(
        1.0 / 60.0,
        WeaponInput { aiming: false, fire: true, reload: false },
        aim,
        &physics,
        None,
        None,
        &mut fx,
        None,
    );
    assert_eq!(app.dry_fires(), 1);
    assert_eq!(app.shots_fired(), 8);
    assert_eq!(fx.flashes.len(), 8);
    assert_eq!(fx.tracers.len(), 8);
}

/// Sink that refuses every request, as a full FX channel does.
struct RefusingFx;

impl WeaponFxSink for RefusingFx {
    fn advance(&mut self, _dt: f32) {}
    fn muzzle_flash(&mut self, _tick: u64, _f: MuzzleFlash) -> bool {
        false
    }
    fn tracer(&mut self, _tick: u64, _t: Tracer) -> bool {
        false
    }
    fn impact(&mut self, _tick: u64, _i: ImpactFx) -> bool {
        false
    }
    fn defer_shot(&mut self, _tick: u64, _o: [f32; 3], _seed: u32, _suppressed: bool) -> bool {
        false
    }
    fn defer_click(&mut self, _tick: u64, _r: &'static str) -> bool {
        false
    }
}

/// Plan 98 A/1: a refused insertion (full sink) is returned to the caller
/// and counted on the weapon, never a silent loss; the shot fact itself is
/// still produced once.
#[test]
fn refused_fx_insertion_is_returned_and_counted() {
    let Some(registry) = load_registry() else {
        return;
    };
    let mut app = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 0).expect("pm");
    let physics = RapierPhysicsWorld::new();
    let mut fx = RefusingFx;
    let aim = aim_down_range();
    app.update(
        1.0 / 60.0,
        WeaponInput {
            aiming: false,
            fire: true,
            reload: false,
        },
        aim,
        &physics,
        None,
        None,
        &mut fx,
        None,
    );
    assert_eq!(app.shots_fired(), 1);
    assert_eq!(app.ammo(), (7, 24));
    // One flash, one tracer (miss: no impact) and one deferred shot sound.
    assert_eq!(app.fx_refused(), 3, "flash + tracer + deferred shot sound");
    assert_eq!(app.events_drained, 2, "ShotFired + BulletImpact");
}

#[test]
fn reload_completes_and_moves_reserve_rounds() {
    let Some(registry) = load_registry() else {
        return;
    };
    let mut app = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 0).expect("pm");
    let physics = RapierPhysicsWorld::new();
    let mut fx = RecordingFx::default();
    let aim = aim_down_range();
    // Fire one round: 8 -> 7.
    app.update(1.0 / 60.0, WeaponInput { aiming: false, fire: true, reload: false }, aim, &physics, None, None, &mut fx, None);
    assert_eq!(app.ammo(), (7, 24));

    // Reload press queues the command; the same frame tick consumes it.
    app.update(1.0 / 60.0, WeaponInput { aiming: false, fire: false, reload: true }, aim, &physics, None, None, &mut fx, None);
    assert_eq!(app.reloads_done(), 0);
    let shooter = app.manager().shooters[0];
    assert_ne!(shooter.reload_end_tick, NO_TICK, "reload should be running");
    assert_eq!(shooter.reload_stage, gwe_headless::sim::ShotReloadStage::Mid);
    let visual = app.visual_frame();
    let reload = visual.reload.expect("confirmed reload has a presentation window");
    assert_eq!(reload.started, visual.tick);
    assert_eq!(reload.ends, shooter.reload_end_tick);
    assert!(!reload.empty);
    assert_eq!(visual.shot_tick, None);

    // Default reload is 2 s = 120 weapon ticks.
    step_frames(&mut app, &physics, &mut fx, 119, None, None);
    assert_eq!(app.reloads_done(), 0);
    assert_eq!(app.ammo(), (7, 24));
    step_frames(&mut app, &physics, &mut fx, 1, None, None);
    assert_eq!(app.reloads_done(), 1);
    assert_eq!(app.ammo(), (8, 23));
    assert_eq!(app.manager().shooters[0].reload_end_tick, NO_TICK);
    assert_eq!(app.visual_frame().reload, None);
    // Click/reload roles are not in the audio bank: skipped with a note
    // (audio disabled in tests -> skipped counter increments).
    assert!(app.clicks_skipped >= 1);

    // Reload on a full magazine is rejected (`NothingToReload`).
    app.update(1.0 / 60.0, WeaponInput { aiming: false, fire: false, reload: true }, aim, &physics, None, None, &mut fx, None);
    assert_eq!(app.rejected(), 1);
    assert_eq!(app.ammo(), (8, 23));
}

#[test]
fn action_windows_follow_shotgun_stages_and_jam_clear() {
    let Some(registry) = load_registry() else { return };
    let physics = RapierPhysicsWorld::new();
    let mut fx = RecordingFx::default();
    let mut shotgun = WeaponApp::from_section(&registry, "wpn_mp153_bas", Some(ROOT), 0).unwrap();
    assert!(shotgun.manager.shooters[0].config.tri_state_reload);
    shotgun.manager.shooters[0].magazine = 0;
    step_frames(&mut shotgun, &physics, &mut fx, 1, None, Some(0));
    let open = shotgun.visual_frame().reload.expect("open stage");
    assert_eq!(open.animation, ReloadAnimation::Open);
    assert!(open.empty);
    let mut inserts = Vec::new();
    let mut close = None;
    for _ in 0..600 {
        step_frames(&mut shotgun, &physics, &mut fx, 1, None, None);
        let Some(pose) = shotgun.visual_frame().reload else { break };
        assert_eq!(pose.ends, shotgun.manager.shooters[0].reload_stage_end_tick);
        if pose.animation == ReloadAnimation::Insert && inserts.last() != Some(&pose) {
            inserts.push(pose);
        }
        if pose.animation == ReloadAnimation::Close {
            close = Some(pose);
        }
    }
    assert!(inserts.len() > 1, "each cartridge receives its own clip interval");
    assert!(inserts[0].empty);
    assert!(!inserts[1].empty);
    assert_eq!(open.ends, inserts[0].started);
    assert!(inserts.windows(2).all(|pair| pair[0].ends == pair[1].started));
    let close = close.expect("close stage");
    assert_eq!(inserts.last().unwrap().ends, close.started);
    assert!(close.empty);
    assert_eq!(shotgun.reloads_done(), 1);
    assert!(shotgun.visual_frame().reload.is_none());

    let mut jammed = WeaponApp::from_section(&registry, "wpn_ak74_n", Some(ROOT), 0).unwrap();
    jammed.manager.shooters[0].misfire = true;
    let ammo = jammed.ammo();
    step_frames(&mut jammed, &physics, &mut fx, 1, None, Some(0));
    let clear = jammed.visual_frame().reload.expect("jam clear interval");
    assert_eq!(clear.animation, ReloadAnimation::ClearJam);
    assert!(jammed.visual_frame().shot_tick.is_none());
    step_frames(&mut jammed, &physics, &mut fx, (clear.ends - clear.started) as usize, None, None);
    assert!(!jammed.manager.shooters[0].misfire);
    assert!(jammed.visual_frame().reload.is_none());
    assert_eq!(jammed.ammo(), ammo);
    assert_eq!(jammed.reloads_done(), 0);
}

#[test]
fn muzzle_effects_respect_low_cover_and_the_confirmed_shot_range() {
    let mut physics = RapierPhysicsWorld::new();
    let aim = aim_down_range();
    let fallback = camera_muzzle_fallback(aim.origin, aim.direction);
    let clear = Some([0.0, 1.6, -10.0]);
    assert_eq!(muzzle::clip_to_cover(&physics, aim.origin, fallback, clear), fallback);
    // The shot hits a narrow edge in front of an otherwise clear muzzle.
    let edge = Some([0.0, 1.6, -0.30]);
    let clipped = muzzle::clip_to_cover(&physics, aim.origin, fallback, edge);
    assert!((-0.30..0.0).contains(&clipped[2]));

    // Now the eye clears the parapet but the lower, offset muzzle does not.
    physics
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.5, 0.1, 0.05))
                .at(PVec3::new(0.0, 1.46, -0.30)),
        )
        .unwrap();
    physics.step(1.0 / 60.0);
    assert!(!physics.cast_ray_world(
        PVec3::from_array(aim.origin), PVec3::from_array(aim.direction), 10.0,
    ).hit);
    let clipped = muzzle::clip_to_cover(&physics, aim.origin, fallback, clear);
    assert!((-0.25..-0.23).contains(&clipped[2]));
    assert!((clipped[0] / clipped[2] - fallback[0] / fallback[2]).abs() < 1e-5);
}

#[test]
fn tracer_clears_cover_beyond_the_barrel_without_moving_the_flash() {
    let mut physics = RapierPhysicsWorld::new();
    let eye = [0.0, 1.6, 0.0];
    let barrel = [0.12, 1.48, -0.45];
    let target = [0.0, 1.6, -10.0];
    assert_eq!(muzzle::tracer_start(&physics, eye, barrel, target), barrel);
    physics
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(0.5, 0.1, 0.05))
                .at(PVec3::new(0.0, 1.46, -0.75)),
        )
        .unwrap();
    physics.step(1.0 / 60.0);
    assert_eq!(muzzle::clip_to_cover(&physics, eye, barrel, Some(target)), barrel);
    assert_eq!(muzzle::tracer_start(&physics, eye, barrel, target), [0.0, 1.6, -0.45]);
    assert_eq!(muzzle::tracer_start(&physics, eye, [0.0, 1.6, 0.1], target), eye);
}

#[test]
fn close_wall_limits_flash_and_tracer_without_changing_the_bullet() {
    let Some(registry) = load_registry() else {
        return;
    };
    let mut physics = RapierPhysicsWorld::new();
    physics
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(1.0, 1.0, 0.05))
                .at(PVec3::new(0.0, 1.6, -0.35)),
        )
        .unwrap();
    physics.step(1.0 / 60.0);
    for muzzle in [None, Some([0.01, 1.52, -0.85])] {
        let mut app = WeaponApp::from_section(&registry, "wpn_ak74_n", Some(ROOT), 0).unwrap();
        let mut fx = RecordingFx::default();
        app.update(
            1.0 / 60.0,
            WeaponInput { aiming: false, fire: true, reload: false },
            aim_down_range(),
            &physics,
            None,
            muzzle,
            &mut fx,
            None,
        );
        let bullet = app.manager().latest_bullet().unwrap();
        assert_eq!(bullet.origin, aim_down_range().origin);
        assert_eq!(bullet.kind, BulletKind::LevelImpact);
        assert!((bullet.end[2] + 0.30).abs() < 1e-4);
        assert_eq!(app.ammo(), (29, 90));
        assert_eq!(fx.tracers[0].end, bullet.end);
        assert_eq!(fx.flashes[0].pos, fx.tracers[0].start);
        assert!((bullet.end[2]..0.0).contains(&fx.tracers[0].start[2]));
    }
}

#[test]
fn hitscan_against_test_physics_world_reports_level_impact() {
    let Some(registry) = load_registry() else {
        return;
    };
    // Real Rapier world with one static box 4 m ahead of the eye.
    let mut physics = RapierPhysicsWorld::new();
    physics
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(1.0, 1.0, 1.0))
                .at(PVec3::new(0.0, 1.6, -5.0)),
        )
        .expect("static box");
    physics.step(1.0 / 60.0);

    let mut app = WeaponApp::from_section(&registry, "wpn_ak74_n", Some(ROOT), 0).expect("ak74");
    let mut fx = RecordingFx::default();
    app.update(
        1.0 / 60.0,
        WeaponInput { aiming: false, fire: true, reload: false },
        aim_down_range(),
        &physics,
        None,
        Some([0.1, 1.5, -0.4]),
        &mut fx,
        None,
    );
    assert_eq!(app.shots_fired(), 1);
    assert_eq!(app.ammo(), (29, 90));
    assert_eq!(app.manager().stats.level_impacts, 1);
    assert_eq!(app.manager().stats.misses, 0);
    let bullet = app.manager().latest_bullet().expect("bullet");
    assert_eq!(bullet.kind, BulletKind::LevelImpact);
    assert_eq!(bullet.damage, 0.0);
    // Front face of the box at z = -4 (small spread jitter on x/y).
    assert!((bullet.end[2] + 4.0).abs() < 0.1, "hit z {}", bullet.end[2]);
    assert!(bullet.end[0].abs() <= 1.0 && (bullet.end[1] - 1.6).abs() <= 1.0);
    assert_eq!(fx.tracers.len(), 1);
    assert_eq!(fx.impacts.len(), 1);
    // Muzzle passed in (viewmodel muzzle bone) starts the tracer.
    assert_eq!(fx.tracers[0].start, [0.1, 1.5, -0.4]);
    assert_eq!(fx.tracers[0].end, bullet.end);
    assert_eq!(fx.impacts[0].pos, bullet.end);
    // The muzzle flash also sits at the supplied muzzle.
    assert_eq!(fx.flashes[0].pos, [0.1, 1.5, -0.4]);

    // Without geometry the same shot is a miss and spawns no impact.
    let empty = RapierPhysicsWorld::new();
    step_frames(&mut app, &empty, &mut fx, 7, None, None);
    let tracers_before = fx.tracers.len();
    let impacts_before = fx.impacts.len();
    app.update(
        1.0 / 60.0,
        WeaponInput { aiming: false, fire: true, reload: false },
        aim_down_range(),
        &empty,
        None,
        Some([0.1, 1.5, -0.4]),
        &mut fx,
        None,
    );
    assert_eq!(app.manager().stats.misses, 1);
    assert_eq!(fx.tracers.len(), tracers_before + 1);
    assert_eq!(fx.impacts.len(), impacts_before);
    assert_eq!(
        app.manager().latest_bullet().map(|b| b.kind),
        Some(BulletKind::Miss)
    );
}

#[test]
fn auto_fire_cycles_and_reloads() {
    let Some(registry) = load_registry() else {
        return;
    };
    // `--weapon-auto`: one synthetic shot every 12 weapon ticks (PM interval
    // 11), auto reload when the magazine is empty.
    let mut app = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 12).expect("pm");
    let physics = RapierPhysicsWorld::new();
    let mut fx = RecordingFx::default();
    step_frames(&mut app, &physics, &mut fx, 400, None, None);
    assert!(app.shots_fired() >= 9, "shots {}", app.shots_fired());
    assert!(app.reloads_done() >= 1, "reloads {}", app.reloads_done());
    assert_eq!(fx.flashes.len() as u64, app.shots_fired());
    assert_eq!(fx.tracers.len() as u64, app.shots_fired());
    assert!(fx.impacts.is_empty(), "no geometry -> no impacts");
}

#[test]
fn camera_muzzle_fallback_places_the_muzzle_in_front_below_right() {
    let p = camera_muzzle_fallback([0.0, 1.6, 0.0], [0.0, 0.0, -1.0]);
    assert!((p[0] - 0.12).abs() < 1.0e-5, "{p:?}");
    assert!((p[1] - 1.48).abs() < 1.0e-5, "{p:?}");
    assert!((p[2] + 0.45).abs() < 1.0e-5, "{p:?}");
    // Looking straight up: right/up basis degenerates -> forward only.
    let up = camera_muzzle_fallback([0.0, 1.6, 0.0], [0.0, 1.0, 0.0]);
    assert!((up[0]).abs() < 1.0e-5, "{up:?}");
    assert!((up[1] - 2.05).abs() < 1.0e-5, "{up:?}");
    assert!((up[2]).abs() < 1.0e-5, "{up:?}");
    // Zero / non-finite direction returns the eye unchanged.
    assert_eq!(camera_muzzle_fallback([1.0, 2.0, 3.0], [0.0, 0.0, 0.0]), [1.0, 2.0, 3.0]);
    assert_eq!(
        camera_muzzle_fallback([1.0, 2.0, 3.0], [f32::NAN, 0.0, 0.0]),
        [1.0, 2.0, 3.0]
    );
}

#[test]
fn viewmodel_muzzle_bone_is_found_on_the_real_hud_model() {
    let model_rel = "dynamics/weapons/wpn_bas/wpn_ak74_n/wpn_ak74_n_hud.ogf";
    if !Path::new(ROOT).join("gamedata/meshes").join(model_rel).is_file() {
        eprintln!("skip: HUD model not present under {ROOT}");
        return;
    }
    let mut vm = ViewModelApp::load(ROOT, model_rel, false).expect("load hud model");
    // Before any applied frame there is no world transform: no muzzle.
    assert_eq!(muzzle_from_viewmodel(&vm), None);
    // After a frame transform is fixed the `muzzle` bone gives a finite point.
    vm.set_applied_for_test(glam::Mat4::IDENTITY);
    let pos = muzzle_from_viewmodel(&vm).expect("muzzle bone on the AK-74 HUD model");
    assert!(pos.iter().all(|v| v.is_finite()), "{pos:?}");
    // A translation of the HUD rig moves the muzzle with it.
    vm.set_applied_for_test(glam::Mat4::from_translation(glam::Vec3::new(10.0, 0.0, 0.0)));
    let moved = muzzle_from_viewmodel(&vm).expect("muzzle");
    assert!((moved[0] - (pos[0] + 10.0)).abs() < 1.0e-4, "{moved:?} vs {pos:?}");
}

// ---- Plan 62 §4 T1: the shared clock owner --------------------------------

#[test]
fn weapon_keeps_the_remainder_over_the_90_plus_11_ms_tape() {
    let Some(registry) = load_registry() else {
        return;
    };
    let mut app = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 0).expect("pm");
    let physics = RapierPhysicsWorld::new();
    let mut fx = RecordingFx::default();
    let aim = aim_down_range();

    // 90 ms at 60 Hz with the cap of 4: 4 ticks and a 6.667 ms remainder.
    // The old driver zeroed the remainder here and ran 0 ticks in the next
    // 11 ms frame; the shared owner keeps it and runs the 5th tick.
    let first = app.update(
        0.090,
        WeaponInput::default(),
        aim,
        &physics,
        None,
        None,
        &mut fx,
        None,
    );
    assert_eq!(first.steps, 4);
    assert_eq!(first.dropped_steps, 1);
    assert_eq!(first.ticks().collect::<Vec<_>>(), vec![1, 2, 3, 4]);
    assert_eq!(first.last_tick, app.tick_counter());
    assert!(
        (first.remainder - 6.666_666e-3).abs() < 1.0e-6,
        "remainder {}",
        first.remainder
    );
    let second = app.update(
        0.011,
        WeaponInput::default(),
        aim,
        &physics,
        None,
        None,
        &mut fx,
        None,
    );
    assert_eq!(second.steps, 1, "the kept remainder reaches the next tick");
    assert_eq!(second.ticks().collect::<Vec<_>>(), vec![5]);
    assert_eq!(second.dropped_steps, 0);
    assert_eq!(app.tick_counter(), 5);

    // The world clock with the same rate and cap runs the same 4 + 1 ticks.
    let mut world =
        gwe_core::fixed_clock::FixedClock::new(WEAPON_HZ, MAX_TICKS_PER_FRAME);
    let w1 = world.schedule(0.090, gwe_core::fixed_clock::PausePolicy::Run);
    let w2 = world.schedule(0.011, gwe_core::fixed_clock::PausePolicy::Run);
    assert_eq!(w1.steps, first.steps);
    assert_eq!(w2.steps, second.steps);
    assert_eq!(world.tick(), app.tick_counter());
    assert_eq!(world.dropped_steps(), 1);
    assert!((world.remainder() - second.remainder).abs() < 1.0e-12);
}

#[test]
fn stepping_before_presentation_preserves_confirmations_and_contacts() {
    let Some(registry) = load_registry() else { return };
    let mut baseline = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 0).unwrap();
    let mut split = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 0).unwrap();
    let physics = RapierPhysicsWorld::new();
    let mut expected = RecordingFx::default();
    let mut observed = RecordingFx::default();
    let profile = Profile::parse("0.4, 100").unwrap();
    split.feedback_profile = profile;
    let aim = aim_down_range();
    for frame in 0..180 {
        let input = WeaponInput { aiming: false, fire: frame % 12 == 0, reload: frame == 110 };
        let dt = if frame % 7 == 0 { 0.045 } else { 0.009 };
        let baseline_plan = baseline.update(dt, input, aim, &physics, None, None, &mut expected, None);
        let plan = split.standalone_schedule(dt, false);
        assert_eq!(plan, baseline_plan);
        split.step_schedule(&plan, input, aim, &physics, None, |_| {});
        assert_eq!(split.visual_frame().shot_tick, baseline.visual_frame().shot_tick);
        if plan.steps > 0 {
            split.present_schedule(aim, &physics, None, &mut observed, None);
            assert_eq!(split.events, baseline.events);
        }
        assert_eq!(split.ammo(), baseline.ammo());
        assert_eq!(split.manager.shooters[0].rng, baseline.manager.shooters[0].rng);
    }
    assert_eq!(expected.flashes, observed.flashes);
    assert_eq!(expected.tracers, observed.tracers);
    assert_eq!(expected.impacts, observed.impacts);
    assert!(!observed.flashes.is_empty());
}

#[test]
fn restored_world_drops_future_fire_deadlines_and_unconsumed_commands() {
    let Some(registry) = load_registry() else { return };
    let mut app = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 0).unwrap();
    let physics = RapierPhysicsWorld::new();
    let mut fx = RecordingFx::default();
    step_frames(&mut app, &physics, &mut fx, 100, None, None);
    step_frames(&mut app, &physics, &mut fx, 1, Some(1), None);
    app.queue_reload();
    assert_eq!(app.manager.pending_commands(), 1);
    assert!(app.manager.shooters[0].next_fire_tick > 100);
    let rng = app.manager.shooters[0].rng;
    app.begin_world(20, 0.003).unwrap();
    assert_eq!(app.tick_counter(), 20);
    assert_eq!(app.clock.remainder(), 0.003);
    assert_eq!(app.manager.pending_commands(), 0);
    assert_eq!(app.manager.shooters[0].rng, rng);
    assert_eq!(app.ammo(), (7, 24));
    step_frames(&mut app, &physics, &mut fx, 1, Some(1), None);
    assert_eq!(app.shots_fired(), 2);
    assert_eq!(app.ammo(), (6, 24));
    assert_eq!(app.rejected(), 0);
    let visual = app.visual_frame();
    assert_eq!(visual.shot_tick, Some(app.tick_counter()));
    step_frames(&mut app, &physics, &mut fx, 1, None, Some(0));
    assert_ne!(app.manager.shooters[0].reload_end_tick, NO_TICK);
    assert!(app.visual_frame().reload.is_some());
    app.begin_world(300, 0.).unwrap();
    assert_eq!(app.manager.shooters[0].reload_end_tick, NO_TICK);
    let restored = app.visual_frame();
    assert_ne!(restored.epoch, visual.epoch);
    assert_eq!(restored.reload, None);
    assert_eq!(restored.shot_tick, None);
    assert_eq!(app.ammo(), (6, 24));
}

#[test]
fn a_single_fire_press_fires_once_on_a_four_tick_catch_up() {
    let Some(registry) = load_registry() else {
        return;
    };
    let mut app = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 0).expect("pm");
    let physics = RapierPhysicsWorld::new();
    let mut fx = RecordingFx::default();
    let aim = aim_down_range();
    let plan = app.update(
        0.067,
        WeaponInput {
            aiming: false,
            fire: true,
            reload: false,
        },
        aim,
        &physics,
        None,
        None,
        &mut fx,
        None,
    );
    assert_eq!(plan.steps, 4);
    assert_eq!(plan.ticks().collect::<Vec<_>>(), vec![1, 2, 3, 4]);
    assert_eq!(
        app.shots_fired(),
        1,
        "one press fires once, not once per catch-up tick"
    );
    assert_eq!(app.ammo(), (7, 24));
    assert_eq!(app.manager().stats.shots, 1);
    assert_eq!(fx.flashes.len(), 1);
}

#[test]
fn a_zero_step_frame_keeps_the_fire_command_for_the_next_tick() {
    let Some(registry) = load_registry() else {
        return;
    };
    let mut app = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 0).expect("pm");
    let physics = RapierPhysicsWorld::new();
    let mut fx = RecordingFx::default();
    let aim = aim_down_range();
    // 8 ms at 60 Hz: no tick due; the press is queued, not lost and not
    // repeated.
    let first = app.update(
        0.008,
        WeaponInput {
            aiming: false,
            fire: true,
            reload: false,
        },
        aim,
        &physics,
        None,
        None,
        &mut fx,
        None,
    );
    assert_eq!(first.steps, 0);
    assert_eq!(app.shots_fired(), 0);
    assert_eq!(app.manager().pending_commands(), 1, "the press waits for a tick");
    assert_eq!(app.tick_counter(), 0);
    let second = app.update(
        0.008,
        WeaponInput::default(),
        aim,
        &physics,
        None,
        None,
        &mut fx,
        None,
    );
    assert_eq!(second.steps, 0, "16 ms is still below one 60 Hz step");
    assert_eq!(app.manager().pending_commands(), 1);
    let third = app.update(
        0.008,
        WeaponInput::default(),
        aim,
        &physics,
        None,
        None,
        &mut fx,
        None,
    );
    assert_eq!(third.steps, 1, "3 x 8 ms = 24 ms reaches the step");
    assert_eq!(third.ticks().collect::<Vec<_>>(), vec![1]);
    assert_eq!(app.shots_fired(), 1);
    assert_eq!(app.ammo(), (7, 24));
    assert_eq!(app.manager().pending_commands(), 0);
}

#[test]
fn a_paused_frame_holds_the_remainder_and_runs_no_weapon_tick() {
    let Some(registry) = load_registry() else {
        return;
    };
    let mut app = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 0).expect("pm");
    let physics = RapierPhysicsWorld::new();
    let mut fx = RecordingFx::default();
    let aim = aim_down_range();
    let first = app.update(
        0.008,
        WeaponInput::default(),
        aim,
        &physics,
        None,
        None,
        &mut fx,
        None,
    );
    let remainder = first.remainder;
    for _ in 0..30 {
        let held = app.update_paused(
            1.0,
            true,
            WeaponInput::default(),
            aim,
            &physics,
            None,
            None,
            &mut fx,
            None,
        );
        assert!(held.held);
        assert_eq!(held.steps, 0);
        assert_eq!(held.remainder, remainder, "pause must not move the remainder");
        assert_eq!(held.lost_time(), 0.0);
    }
    assert_eq!(app.tick_counter(), 0);
    assert_eq!(fx.advances, 1, "bullet FX clock frozen while paused");
    // Resuming continues from the same remainder: 9 ms reaches the step.
    let resumed = app.update(
        0.009,
        WeaponInput::default(),
        aim,
        &physics,
        None,
        None,
        &mut fx,
        None,
    );
    assert_eq!(resumed.steps, 1);
    assert_eq!(resumed.ticks().collect::<Vec<_>>(), vec![1]);
    assert_eq!(app.tick_counter(), 1);
}

#[test]
fn standalone_pause_preserves_queued_fire_reload_and_auto_cadence() {
    let Some(registry) = load_registry() else {
        return;
    };
    let physics = RapierPhysicsWorld::new();
    let mut fx = RecordingFx::default();
    let mut app = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 12).unwrap();
    let aim = aim_down_range();
    let queued = app.update(
        0.008,
        WeaponInput { aiming: false, fire: true, reload: false },
        aim, &physics, None, None, &mut fx, None,
    );
    assert_eq!(queued.steps, 0);
    // The window suppresses new edges while paused. Commands accepted before
    // the pause and the automatic fire interval must remain on the same tick.
    let hold = |app: &mut WeaponApp, fx: &mut RecordingFx| {
        let before = (app.tick_counter(), app.ammo(), app.shots_fired(), fx.advances);
        let remainder = app.clock.remainder();
        for _ in 0..40 {
            let plan = app.update_paused(
                0.5, true, WeaponInput::default(), aim, &physics, None, None, fx, None,
            );
            assert!(plan.held);
            assert_eq!(plan.steps, 0);
            assert_eq!(plan.remainder, remainder);
        }
        assert_eq!((app.tick_counter(), app.ammo(), app.shots_fired(), fx.advances), before);
    };
    hold(&mut app, &mut fx);
    assert_eq!(app.shots_fired(), 0);
    step_frames(&mut app, &physics, &mut fx, 1, None, None);
    assert_eq!(app.ammo(), (7, 24));
    assert_eq!(app.shots_fired(), 1);
    step_frames(&mut app, &physics, &mut fx, 1, None, Some(0));
    let end = app.manager().shooters[0].reload_end_tick;
    assert_ne!(end, NO_TICK);
    hold(&mut app, &mut fx);
    assert_eq!(app.manager().shooters[0].reload_end_tick, end);
    assert_eq!(app.reloads_done(), 0);
    step_frames(&mut app, &physics, &mut fx, 120, None, None);
    assert_eq!(app.reloads_done(), 1);
    assert_eq!(app.ammo(), (8, 23));
    assert_eq!(app.tick_counter(), 122);
    hold(&mut app, &mut fx);
    step_frames(&mut app, &physics, &mut fx, 10, None, None);
    assert_eq!(app.tick_counter(), 132);
    assert_eq!(app.shots_fired(), 2);
    assert_eq!(fx.flashes.len(), 2);
}

/// Plan 101A/S3: a fire press queued on a zero-step frame (`--play --weapon`
/// without `--sim` is the reported case) is a one-shot command of that world;
/// the world reset (`begin_world`, now driven by the windowed load generation
/// even without a simulation) drops it instead of carrying it into the
/// restored world.
#[test]
fn zero_step_queued_fire_is_dropped_by_the_world_reset() {
    let Some(registry) = load_registry() else {
        return;
    };
    let mut app = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 0).expect("pm");
    let physics = RapierPhysicsWorld::new();
    let mut fx = RecordingFx::default();
    let aim = aim_down_range();
    let plan = app.update(
        0.0,
        WeaponInput {
            aiming: false,
            fire: true,
            reload: false,
        },
        aim,
        &physics,
        None,
        None,
        &mut fx,
        None,
    );
    assert_eq!(plan.steps, 0, "zero-step frame queues without firing");
    assert_eq!(app.manager.pending_commands(), 1);
    assert_eq!(app.shots_fired(), 0);
    // Successful load: begin_world with the standalone clock state.
    let tick = app.tick_counter();
    let remainder = app.remainder();
    app.begin_world(tick, remainder).expect("world reset");
    assert_eq!(app.manager.pending_commands(), 0, "queued fire is dropped");
    assert_eq!(app.ammo(), (8, 24), "ammo is carried, the shot did not fire");
    step_frames(&mut app, &physics, &mut fx, 2, None, None);
    assert_eq!(app.shots_fired(), 0, "the old fire press never fires in the restored world");
    assert_eq!(app.ammo(), (8, 24));
}

#[test]
fn material_contacts_use_real_normal_and_preserve_unknown_fallback() {
    use gwe_physics::ImpactSurface::*;
    let fx = |surface, normal| super::contact_fx(
        [1.0; 3], [0.0, 1.0, 0.0], normal, surface, super::BulletKind::LevelImpact,
    );
    let metal = fx(Some(Metal), Some([1.0, 0.0, 0.0]));
    assert_eq!(metal.kind, gwe_render::ImpactKind::Sparks);
    assert_eq!(metal.normal, [1.0, 0.0, 0.0]);
    assert_eq!(metal.mark, Some(gwe_render::bullet_fx::MarkMaterial::Metal));
    let actor = super::contact_fx(
        [1.0; 3], metal.normal, Some(metal.normal), Some(Metal), super::BulletKind::ActorHit,
    );
    assert_eq!(actor.mark, None);
    let glass = fx(Some(Glass), Some([0.0; 3]));
    assert_eq!(glass.kind, gwe_render::ImpactKind::Sparks);
    assert_eq!(glass.normal, [0.0, 1.0, 0.0]);
    assert_eq!(glass.mark, None);
    assert!(glass.size < metal.size && glass.life < metal.life);
    assert!(glass.color[2] > glass.color[0] && metal.color[0] > metal.color[2]);
    for surface in [Wood, Masonry, Soil] {
        let dust = fx(Some(surface), None);
        assert_eq!(dust.kind, gwe_render::ImpactKind::Dust);
        assert!(dust.life > metal.life);
    }
    let unknown = fx(None, Some([f32::NAN; 3]));
    assert_eq!(unknown.normal, [0.0, 1.0, 0.0]);
    assert_eq!(unknown.color, super::IMPACT_DEFAULT_COLOR);
}

#[test]
fn ui_takeover_cancels_the_zero_tick_shot_and_reload() {
    let Some(registry) = load_registry() else { return };
    let mut app = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 0).expect("pm");
    let physics = RapierPhysicsWorld::new();
    let mut fx = RecordingFx::default();
    let aim = aim_down_range();
    let input = WeaponInput { aiming: false, fire: true, reload: true };
    app.update(0., input, aim, &physics, None, None, &mut fx, None);
    assert_eq!(app.manager.pending_commands(), 2);
    app.cancel_input();
    assert_eq!(app.manager.pending_commands(), 0);
    app.update(0.05, WeaponInput::default(), aim, &physics, None, None, &mut fx, None);
    assert_eq!(app.shots_fired(), 0);
}

#[test]
fn equipped_shot_tick_spends_only_confirmed_rounds_from_the_worn_copy() {
    let Some(registry) = load_registry() else { return };
    let section = "wpn_pm_bas";
    let db = gwe_items::EquipmentDb::from_config(registry.configs().unwrap());
    let mut gear = gwe_items::EquipmentState::new();
    let inv = gwe_lua_api::SharedInventory::empty();
    let ammo = registry.get(section).unwrap().weapon.as_ref().unwrap()
        .ammo_class.iter().find(|k| registry.get(k).is_some()).unwrap();
    let (a,b) = inv.with_lock(|bag| {
        bag.add(section, 2);
        let a = bag.identify(section).unwrap();
        let b = bag.identify(section).unwrap();
        bag.add(ammo, 2);
        assert!(bag.load_box(&registry, a, ammo, 5));
        assert!(bag.load_box(&registry, b, ammo, 1));
        gear.equip_instance(bag, &db, b).unwrap();
        (a,b)
    });
    let mut app = WeaponApp::from_section(&registry, section, Some(ROOT), 0).unwrap();
    app.bind_inventory(inv.clone());
    let physics = RapierPhysicsWorld::new();
    let mut fx = RecordingFx::default();
    let fire = WeaponInput { aiming: false, fire: true, reload: false };
    let step = |app: &mut WeaponApp, fx: &mut RecordingFx, input| {
        app.update(1.0 / 60.0, input, aim_down_range(), &physics, None, None, fx, None);
    };
    step(&mut app, &mut fx, fire);
    assert_eq!(app.shots_fired(), 1);
    assert_eq!(app.ammo(), (0,0));
    let revision = inv.revision();
    step(&mut app, &mut fx, fire);
    assert_eq!(revision, inv.revision());
    inv.with_lock(|bag| {
        assert!(bag.instances().find(|v| v.id == b).unwrap().magazine.is_none());
        gear.equip_instance(bag, &db, a).unwrap();
    });
    step(&mut app, &mut fx, WeaponInput::default());
    assert_eq!(app.ammo(), (5,0));
    app.begin_world(0,0.).unwrap();
    step(&mut app, &mut fx, fire);
    assert_eq!(app.ammo(), (4,0));
    inv.with_lock(|bag| {
        assert_eq!(bag.instances().find(|v| v.id == a).unwrap().magazine.as_ref().unwrap().1,4);
    });
}

#[test]
fn paired_contact_never_reuses_a_truncated_or_foreign_shot() {
    let impact = ShotEvent::BulletImpact {
        tick: 20, shooter: 7, bullet: 42, normal: None, surface: None,
        kind: BulletKind::Miss, point: [1., 2., 3.], target: None,
    };
    assert_eq!(paired_contact(Some(&impact), 20, 7, 42), Some((42, [1., 2., 3.])));
    assert_eq!(paired_contact(Some(&impact), 21, 7, 42), None);
    assert_eq!(paired_contact(Some(&impact), 20, 8, 42), None);
    assert_eq!(paired_contact(Some(&impact), 20, 7, 43), None);
    assert_eq!(paired_contact(None, 20, 7, 42), None);
}

#[test]
fn player_projectile_spends_once_and_delays_tracer() {
    let Some(registry) = load_registry() else { return };
    let mut app = WeaponApp::from_section(&registry, "wpn_pm_bas", Some(ROOT), 0).unwrap();
    let physics = RapierPhysicsWorld::new();
    let mut fx = RecordingFx::default();
    assert!(app.set_projectile_speed(600));
    for n in 0..8 {
        app.update(1.0 / 60.0, WeaponInput { aiming: false, fire: n == 0, reload: false }, aim_down_range(), &physics, None, None, &mut fx, None);
        assert_eq!(app.ammo(), (7, 24));
        if n == 0 {
            assert!(fx.tracers.is_empty());
            assert!(!app.set_projectile_speed(0));
        }
    }
    assert_eq!(fx.tracers.len(), 1);
    assert_eq!(app.manager().stats.misses, 1);
}
