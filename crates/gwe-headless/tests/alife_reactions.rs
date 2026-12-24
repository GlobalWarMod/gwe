//! Wave 18C (D24 items 4-5): combat reactions (squad alert, panic, cover,
//! hearing), named Lua events and the offline ALife squads / jobs on the real
//! `factory` level of the GlobalWar content root.
//!
//! Every test skips itself (early return with a message) when
//! `D:\Games\GlobalWarRust` is not present on the machine.

use std::path::PathBuf;
use std::time::Instant;

use gwe_headless::alife_bridge::AlifeBridge;
use gwe_headless::sim::{SimConfig, WorldSim};

const ROOT: &str = r"D:\Games\GlobalWarRust";

fn root_available() -> bool {
    let ok = PathBuf::from(ROOT).join("gamedata").is_dir();
    if !ok {
        eprintln!("skipping wave-18C integration test: {ROOT} is not present");
    }
    ok
}

fn config(agents: usize) -> SimConfig {
    SimConfig {
        root: ROOT.to_owned(),
        level: "factory".to_owned(),
        agents,
        hz: 60,
        plan_budget: 32,
        plan_budget_us: 500,
        nav_budget: 32,
        nav_budget_us: 500,
        alife: true,
        alife_squads: 200,
        alife_rate: 60,
        combat: true,
        ..SimConfig::default()
    }
}

/// Compares the counters and combat/ALife gauges of two worlds.
fn assert_same_state(a: &WorldSim, b: &WorldSim, ctx: &str) {
    let (ca, cb) = (&a.counters, &b.counters);
    let pairs: [(&str, u64, u64); 12] = [
        ("alerts", ca.alerts, cb.alerts),
        ("shots", ca.shots, cb.shots),
        ("hits", ca.hits, cb.hits),
        ("deaths", ca.deaths, cb.deaths),
        ("kills", ca.kills, cb.kills),
        ("wounds", ca.wounds, cb.wounds),
        ("heals", ca.heals, cb.heals),
        ("retreats", ca.retreats, cb.retreats),
        ("combat_los", ca.combat_los, cb.combat_los),
        ("combat_los_blocked", ca.combat_los_blocked, cb.combat_los_blocked),
        ("planned", ca.planned, cb.planned),
        ("executed", ca.executed, cb.executed),
    ];
    for (name, x, y) in pairs {
        assert_eq!(x, y, "{ctx}: counter {name}");
    }
    assert_eq!(
        ca.damage_total.to_bits(),
        cb.damage_total.to_bits(),
        "{ctx}: damage_total"
    );
    let (sa, sb) = (a.combat_summary(), b.combat_summary());
    let spairs: [(&str, u64, u64); 12] = [
        ("alive", sa.alive as u64, sb.alive as u64),
        ("dead", sa.dead as u64, sb.dead as u64),
        ("targets", sa.targets as u64, sb.targets as u64),
        ("engaged", sa.engaged as u64, sb.engaged as u64),
        ("healing", sa.healing as u64, sb.healing as u64),
        ("retreating", sa.retreating as u64, sb.retreating as u64),
        ("panicking", sa.panicking as u64, sb.panicking as u64),
        ("covering", sa.covering as u64, sb.covering as u64),
        ("squad_alerts", sa.squad_alerts, sb.squad_alerts),
        ("hear", sa.hear, sb.hear),
        ("panics", sa.panics, sb.panics),
        ("covers", sa.covers, sb.covers),
    ];
    for (name, x, y) in spairs {
        assert_eq!(x, y, "{ctx}: summary {name}");
    }
    let (aa, ab) = (a.alife().expect("alife A"), b.alife().expect("alife B"));
    assert_eq!(aa.world.stats(), ab.world.stats(), "{ctx}: alife stats");
    // Bridge-local counters (`arrivals`, `offline_moves`, `jobs_changed`,
    // `jobs_last`) are not serialised in the snapshot; they are compared
    // between two uninterrupted runs by `assert_same_bridge_counters`.
    assert_eq!(
        aa.world.squad_job_counts(),
        ab.world.squad_job_counts(),
        "{ctx}: alife job counts"
    );
    for (qa, qb) in aa.world.squads().iter().zip(ab.world.squads().iter()) {
        assert_eq!(qa.id, qb.id);
        assert_eq!(qa.state, qb.state);
        assert_eq!(qa.terrain, qb.terrain);
        assert_eq!(qa.target, qb.target);
        assert_eq!(qa.online, qb.online);
        assert_eq!(qa.position.map(f32::to_bits), qb.position.map(f32::to_bits));
    }
    let (pa, pb) = (a.snapshot(), b.snapshot());
    for i in 0..pa.len() {
        for k in 0..3 {
            assert_eq!(
                pa[i][k].to_bits(),
                pb[i][k].to_bits(),
                "{ctx}: agent {i} axis {k}"
            );
        }
        assert_eq!(a.agent_alive(i), b.agent_alive(i), "{ctx}: agent {i} alive");
        assert_eq!(
            a.agent_hp(i).to_bits(),
            b.agent_hp(i).to_bits(),
            "{ctx}: agent {i} hp"
        );
        assert_eq!(
            a.agent_combat_target(i),
            b.agent_combat_target(i),
            "{ctx}: agent {i} target"
        );
    }
}

/// Compares the bridge-local counters of two uninterrupted runs (`arrivals`,
/// `offline_moves`, `jobs_changed`, `jobs_last`); they are not part of the
/// snapshot container, so a restored world starts them from zero.
fn assert_same_bridge_counters(a: &WorldSim, b: &WorldSim, ctx: &str) {
    let (aa, ab) = (a.alife().expect("alife A"), b.alife().expect("alife B"));
    assert_eq!(aa.arrivals, ab.arrivals, "{ctx}: alife arrivals");
    assert_eq!(aa.offline_moves, ab.offline_moves, "{ctx}: alife offline moves");
    assert_eq!(aa.jobs_changed, ab.jobs_changed, "{ctx}: alife jobs changed");
    assert_eq!(aa.jobs_last, ab.jobs_last, "{ctx}: alife jobs gauge");
}

#[test]
fn alife_squads_jobs_and_combat_reactions_over_400_ticks() {
    if !root_available() {
        return;
    }
    let config = config(512);
    let mut sim = WorldSim::new(&config).expect("world sim must build");
    let started = Instant::now();
    for _ in 0..400 {
        sim.tick();
    }
    let elapsed_ms = started.elapsed().as_secs_f64() * 1e3;
    let avg_ms = elapsed_ms / 400.0;
    println!("wave 18C run: 400 ticks in {elapsed_ms:.1} ms ({avg_ms:.3} ms/tick, debug build)");
    assert!(avg_ms.is_finite(), "tick time must be finite: {avg_ms}");

    // Combat + reactions counters.
    let c = sim.counters;
    let s = sim.combat_summary();
    assert!(c.alerts > 0, "alerts {}", c.alerts);
    assert!(c.shots > 0, "shots {}", c.shots);
    assert!(c.hits > 0, "hits {}", c.hits);
    assert!(c.deaths > 0, "deaths {}", c.deaths);
    assert!(c.retreats > 0, "retreats {}", c.retreats);
    assert!(s.covers > 0, "cover seeks {}", s.covers);
    assert!(s.panics > 0, "panics {}", s.panics);
    assert!(s.hear > 0, "hear events {}", s.hear);
    assert!(s.squad_alerts > 0, "squad alerts {}", s.squad_alerts);
    assert_eq!(s.covers, c.retreats, "every retreat starts one cover seek");
    assert!(c.hits <= c.shots);
    assert_eq!(c.kills, c.deaths, "kills == deaths in real combat");
    println!(
        "reactions: alerts {} retreats {} covers {} panics {} hear {} squad_alerts {} | alive {} dead {}",
        c.alerts, c.retreats, s.covers, s.panics, s.hear, s.squad_alerts, s.alive, s.dead
    );

    // Offline ALife squads, board and jobs.
    let alife: &AlifeBridge = sim.alife().expect("alife bridge");
    let st = alife.world.stats();
    assert_eq!(alife.world.squads().len(), 200);
    assert!(st.squads_online > 0, "online squads {}", st.squads_online);
    assert!(st.squads_offline > 0, "offline squads {}", st.squads_offline);
    assert_eq!(st.squads_online + st.squads_offline, 200);
    assert!(st.movements_started > 0, "offline moves {}", st.movements_started);
    assert!(alife.offline_moves > 0, "offline squad-step moves {}", alife.offline_moves);
    assert!(alife.arrivals > 0, "arrivals {}", alife.arrivals);
    assert!(alife.jobs_changed > 0, "job changes {}", alife.jobs_changed);
    let jobs = alife.world.squad_job_counts();
    assert_eq!(jobs.iter().sum::<u32>(), 200, "job gauge covers all squads");
    let kinds = jobs.iter().filter(|&&n| n > 0).count();
    assert!(kinds >= 3, "several job kinds in use: {jobs:?}");
    let board = alife.world.board_stats();
    assert_eq!(board.terrains, 126, "factory board: 16 real + 110 synthetic");
    assert_eq!(board.synthetic, 110);
    assert_eq!(board.trade + board.rest + board.outpost + board.generic, 126);
    assert_eq!(
        alife.build.board.terrains, board.terrains,
        "build report matches the live board"
    );
    println!(
        "alife: squads 200 online {} offline {} | offline moves {} arrivals {} job changes {} | jobs idle/guard/patrol/sleep/trade {:?}",
        st.squads_online, st.squads_offline, alife.offline_moves, alife.arrivals, alife.jobs_changed, jobs
    );
}

#[test]
fn reactions_and_alife_are_deterministic_and_snapshot_continues() {
    if !root_available() {
        return;
    }
    let mut config = config(192);
    config.alife_squads = 40;
    let mut a = WorldSim::new(&config).expect("world sim A");
    let mut b = WorldSim::new(&config).expect("world sim B");
    for _ in 0..140 {
        a.tick();
        b.tick();
    }
    assert_same_state(&a, &b, "two identical runs");
    assert_same_bridge_counters(&a, &b, "two identical runs");
    assert!(a.combat_summary().squad_alerts > 0 || a.combat_summary().hear > 0);

    // Save at tick 140, load into a fresh world and continue both in lockstep.
    let bytes = a.save_snapshot().expect("save_snapshot");
    let mut c = WorldSim::from_snapshot(&config, &bytes).expect("from_snapshot");
    assert_eq!(c.tick, 140);
    assert_same_state(&a, &c, "snapshot restore");
    for _ in 0..80 {
        a.tick();
        c.tick();
    }
    assert_same_state(&a, &c, "snapshot continuation");
    let sa = a.combat_summary();
    let sc = c.combat_summary();
    assert_eq!(sa.panics, sc.panics);
    assert_eq!(sa.covers, sc.covers);
    assert_eq!(sa.squad_alerts, sc.squad_alerts);
    assert_eq!(sa.hear, sc.hear);
    println!(
        "continuation: panics {} covers {} squad_alerts {} hear {} | alife arrivals {} jobs_changed {}",
        sa.panics, sa.covers, sa.squad_alerts, sa.hear, c.alife().unwrap().arrivals, c.alife().unwrap().jobs_changed
    );
}

#[test]
fn named_events_reach_lua_and_alife_view_is_published() {
    if !root_available() {
        return;
    }
    // Temporary VFS root with a small mod subscribing to the wave-18C events.
    let dir = std::env::temp_dir().join(format!("gwe_headless_18c_{}", std::process::id()));
    let mod_dir = dir.join("scripts").join("events_mod");
    std::fs::create_dir_all(&mod_dir).expect("temp mod dir");
    std::fs::write(
        mod_dir.join("main.lua"),
        r#"
local mod = {
    counts = { hit = 0, actor_damaged = 0, death = 0, hear = 0, squad_alert = 0, trade_started = 0, scheme_switched = 0 },
    last = nil,
}
local NAMES = { "hit", "actor_damaged", "death", "hear", "squad_alert", "trade_started", "scheme_switched" }
function mod.on_load()
    for _, event_name in ipairs(NAMES) do
        local n = event_name
        gwe.events.on(n, function(payload)
            mod.counts[n] = mod.counts[n] + 1
            mod.last = { name = n, damage = payload and payload.damage or 0 }
        end)
    end
    gwe.on("sim_tick", function(ev)
        local s = gwe.alife.squads()
        mod.alife_total = s.total
        mod.alife_terrains = gwe.alife.terrain_count()
        mod.alife_jobs = (s.jobs and s.jobs.guard or 0) + (s.jobs and s.jobs.patrol or 0)
            + (s.jobs and s.jobs.sleep or 0) + (s.jobs and s.jobs.trade or 0) + (s.jobs and s.jobs.idle or 0)
    end)
end
return mod
"#,
    )
    .expect("write temp mod");

    let mut config = config(384);
    config.lua_module = Some("events_mod".to_owned());
    config.lua_root = Some(dir.to_string_lossy().into_owned());
    config.lua_events = 400;
    config.lua_tick_interval = 30;
    let mut sim = WorldSim::new(&config).expect("world sim with lua");
    for _ in 0..300 {
        sim.tick();
    }
    let lua = sim.lua().expect("lua bridge");
    assert_eq!(lua.events_failed, 0, "no Lua handler failed");
    assert_eq!(lua.errors, 0, "no Lua bridge error");
    assert!(lua.named_events > 0, "named events queued: {}", lua.named_events);
    assert!(lua.named_by_kind[0] > 0, "hit events: {:?}", lua.named_by_kind);
    assert!(lua.named_by_kind[2] > 0, "death events: {:?}", lua.named_by_kind);
    assert!(lua.named_by_kind[3] > 0, "hear events: {:?}", lua.named_by_kind);
    assert!(lua.named_by_kind[4] > 0, "squad_alert events: {:?}", lua.named_by_kind);
    assert!(
        lua.named_by_kind[6] > 0,
        "scheme_switched events are part of the named batch: {:?}",
        lua.named_by_kind
    );
    assert!(
        lua.named_delivered >= lua.named_events,
        "every queued event called its handler: delivered {} queued {}",
        lua.named_delivered,
        lua.named_events
    );
    let count = |expr: &str| -> i64 {
        lua.eval(&format!("return {expr}"))
            .unwrap_or_else(|e| panic!("eval `{expr}`: {e}"))
            .as_i64()
            .unwrap_or_else(|| panic!("`{expr}` is not an integer"))
    };
    assert_eq!(count("events_mod.counts.hit"), lua.named_by_kind[0] as i64);
    assert_eq!(count("events_mod.counts.death"), lua.named_by_kind[2] as i64);
    assert_eq!(count("events_mod.counts.hear"), lua.named_by_kind[3] as i64);
    assert_eq!(
        count("events_mod.counts.squad_alert"),
        lua.named_by_kind[4] as i64
    );
    assert_eq!(count("events_mod.counts.trade_started"), 0);
    assert_eq!(
        count("events_mod.counts.scheme_switched"),
        lua.named_by_kind[6] as i64,
        "every scheme_switched event reaches its Lua handler within the budget"
    );
    // The ALife view is published through `gwe.alife.squads()` / `terrain_count()`.
    assert_eq!(count("events_mod.alife_total"), 200);
    assert!(count("events_mod.alife_terrains") >= 16, "terrains published");
    assert!(count("events_mod.alife_jobs") > 0, "job gauge published");
    assert_eq!(count("gwe.alife.squads().total"), 200);
    let last_name = lua
        .eval("return events_mod.last and events_mod.last.name or 'none'")
        .unwrap()
        .as_str()
        .unwrap_or("")
        .to_owned();
    assert!(
        ["hit", "death", "hear", "squad_alert", "scheme_switched"].contains(&last_name.as_str()),
        "last delivered event: {last_name}"
    );
    println!(
        "lua named events: queued {} delivered {} kinds {:?} | alife total {} terrains {}",
        lua.named_events,
        lua.named_delivered,
        lua.named_by_kind,
        count("events_mod.alife_total"),
        count("events_mod.alife_terrains")
    );
    let _ = std::fs::remove_dir_all(&dir);
}
