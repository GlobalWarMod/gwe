//! Plan 111/2A. Lifecycle facts survive budget exhaustion and save boundaries.
//! The world-sim tests need the real game assets (`D:\Games\GlobalWarRust` or
//! the workspace `GlobalWar`); they print a skip line and return when the
//! `labx8` level is absent, like the in-crate tests of `gwe-sim`.

use std::path::{Path, PathBuf};

use gwe_sim::lua_bridge::LuaBridge;
use gwe_sim::sim::{SimConfig, WorldSim};

const ROOTS: [&str; 2] = [r"D:\Games\GlobalWarRust", r"C:\Games\stalker\GW\GlobalWar"];

/// Module used by the world-sim tests: records `scheme_switched`, `death` and
/// `sim_tick` in module fields the test reads back with `demo.*`.
const DEMO_MODULE: &str = r#"local m = { trace = '', count = 0, deaths = 0, death_ids = '', ticks = 0 }
function m.on_load()
    gwe.events.on('scheme_switched', function(e)
        m.count = m.count + 1
        m.trace = m.trace .. e.entity .. '/' .. e.scheme .. ' '
    end)
    gwe.events.on('death', function(e)
        m.deaths = m.deaths + 1
        m.death_ids = m.death_ids .. tostring(e.entity) .. ':' .. tostring(e.killer) .. ' '
        m.death_key = e.event_id
    end)
    gwe.on('sim_tick', function(e) m.ticks = m.ticks + 1 end)
end
return m
"#;

/// Module used by the timer tests: records the fired timer names in order.
const TIMER_MODULE: &str = r#"local m = { fired = '' }
function m.on_load()
    gwe.on('timer', function(e) m.fired = m.fired .. e.text .. ' ' end)
end
return m
"#;

fn game_root(level: &str) -> Option<String> {
    let root = ROOTS.iter().find_map(|root| {
        if Path::new(root)
            .join("gamedata")
            .join("levels")
            .join(level)
            .join("level.cform")
            .exists()
        {
            Some((*root).to_owned())
        } else {
            None
        }
    });
    if root.is_none() {
        eprintln!("skipping: no {level} level.cform on this machine");
    }
    root
}

/// Temp VFS root (`gamedata/scripts/<module>/main.lua`).
struct TempVfs {
    root: PathBuf,
}

impl TempVfs {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("gwe-sim-plan80-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("gamedata").join("scripts")).unwrap();
        Self { root: dir }
    }

    fn write_module(&self, module: &str, source: &str) {
        let path = self
            .root
            .join("gamedata")
            .join("scripts")
            .join(module)
            .join("main.lua");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }

    fn root_string(&self) -> String {
        self.root.to_string_lossy().replace('\\', "/")
    }
}

impl Drop for TempVfs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn config(root: &str, vfs: &TempVfs, agents: usize, events: usize) -> SimConfig {
    SimConfig {
        root: root.to_owned(),
        level: "labx8".to_owned(),
        agents,
        hz: 60,
        plan_budget: 32,
        plan_budget_us: 0,
        nav_budget: 32,
        nav_budget_us: 0,
        lua_module: Some("demo".to_owned()),
        lua_root: Some(vfs.root_string()),
        lua_tick_interval: 1,
        lua_events: events,
        ..SimConfig::default()
    }
}

fn eval_str(lua: &LuaBridge, source: &str) -> String {
    lua.eval(source)
        .unwrap_or_else(|error| panic!("eval failed: {error}\n{source}"))
        .as_str()
        .unwrap_or("")
        .to_owned()
}

fn eval_i64(lua: &LuaBridge, source: &str) -> i64 {
    lua.eval(source)
        .unwrap_or_else(|error| panic!("eval failed: {error}\n{source}"))
        .as_i64()
        .unwrap_or(-1)
}

#[test]
fn scheme_events_preserve_all_twenty_transitions() {
    let Some(root) = game_root("labx8") else {
        return;
    };
    let vfs = TempVfs::new("scheme_overflow");
    vfs.write_module("demo", DEMO_MODULE);
    let cfg = config(&root, &vfs, 2, 200);
    let mut sim = WorldSim::new(&cfg).expect("world sim must build");
    assert_eq!(
        sim.lua().expect("lua bridge").scheme_events_dropped,
        0,
        "nothing dropped before the switches"
    );
    sim.lua()
        .expect("lua bridge")
        .eval("for i = 1, 20 do gwe.logic.set_scheme(0, i % 2 == 1 and 'camper' or 'walker') end")
        .expect("queue 20 scheme commands");

    sim.tick();
    let lua = sim.lua().expect("lua bridge");
    assert_eq!(sim.counters.scheme_switches, 20, "20 transitions applied");
    assert_eq!(
        lua.scheme_events_dropped, 0
    );
    assert_eq!(
        lua.named_throttled, 0,
        "the loss is the per-tick scheme cap, not the --lua-events budget"
    );
    assert_eq!(
        eval_i64(lua, "return demo.count"),
        0,
        "the buffered switches wait for the next tick"
    );

    sim.tick();
    let lua = sim.lua().expect("lua bridge");
    assert_eq!(
        eval_i64(lua, "return demo.count"),
        20
    );
    assert_eq!(
        lua.scheme_events_dropped, 0
    );
}

#[test]
fn lethal_damage_before_the_first_tick_and_between_ticks_delivers_once() {
    let Some(root) = game_root("labx8") else {
        return;
    };
    let vfs = TempVfs::new("death_before_tick");
    vfs.write_module("demo", DEMO_MODULE);
    let mut cfg = config(&root, &vfs, 2, 200);
    cfg.combat = true;

    // Cold: no tick has reset the quota yet (`budget_left == 0`).
    let mut sim = WorldSim::new(&cfg).expect("combat world sim must build");
    let outcome = sim
        .apply_net_damage(0, 100000.0)
        .expect("net damage applied");
    assert_eq!(outcome.hp_after, 0.0, "HP drops to zero immediately");
    assert!(outcome.killed);
    sim.tick();
    let lua = sim.lua().expect("lua bridge");
    assert_eq!(
        eval_i64(lua, "return demo.deaths"),
        1
    );
    assert_eq!(
        lua.named_throttled, 0
    );
    assert_eq!(
        eval_i64(lua, "return demo.ticks"),
        1,
        "sim_tick also arrived"
    );

    // Warm: one tick resets the quota, the same call is delivered.
    let mut warm = WorldSim::new(&cfg).expect("combat world sim must build");
    warm.tick();
    let outcome = warm
        .apply_net_damage(0, 100000.0)
        .expect("net damage applied");
    assert_eq!(outcome.hp_after, 0.0);
    warm.tick();
    let lua = warm.lua().expect("lua bridge");
    assert_eq!(
        eval_i64(lua, "return demo.deaths"),
        1,
        "with a warm quota the death arrives"
    );
    assert_eq!(lua.named_throttled, 0);
    assert_eq!(
        eval_str(lua, "return demo.death_ids"),
        "0:nil "
    );
}

#[test]
fn pending_scheme_tail_survives_restore() {
    let Some(root) = game_root("labx8") else {
        return;
    };
    let vfs = TempVfs::new("scheme_save_load");
    vfs.write_module("demo", DEMO_MODULE);
    let cfg = config(&root, &vfs, 2, 200);

    // Control: continuation without a snapshot.
    let mut control = WorldSim::new(&cfg).expect("world sim must build");
    control
        .lua()
        .expect("lua bridge")
        .eval("gwe.logic.set_scheme(0, 'camper')")
        .expect("queue scheme command");
    control.tick();
    assert_eq!(control.counters.scheme_switches, 1);
    assert_eq!(
        eval_i64(control.lua().expect("lua bridge"), "return demo.count"),
        0,
        "the switch is applied after the tick flushed its buffers"
    );
    control.tick();
    assert_eq!(
        eval_str(control.lua().expect("lua bridge"), "return demo.trace"),
        "0/camper "
    );

    // Same start, saved after tick 1 and restored.
    let mut sim = WorldSim::new(&cfg).expect("world sim must build");
    sim.lua()
        .expect("lua bridge")
        .eval("gwe.logic.set_scheme(0, 'camper')")
        .expect("queue scheme command");
    sim.tick();
    let saved = sim.save_snapshot().expect("snapshot");
    let mut restored = WorldSim::from_snapshot(&cfg, &saved).expect("restore world");
    restored.tick();
    assert_eq!(
        eval_str(restored.lua().expect("lua bridge"), "return demo.trace"),
        "0/camper "
    );
}

#[test]
fn historical_death_cannot_target_a_new_life_or_repeat_after_save() {
    let Some(root) = game_root("labx8") else { return };
    let vfs = TempVfs::new("historical");
    vfs.write_module("demo", DEMO_MODULE);
    let cfg = config(&root, &vfs, 2, 0);
    let mut sim = WorldSim::new(&cfg).unwrap();
    assert!(sim.apply_net_damage(0, 100000.).unwrap().killed);
    assert!(sim.apply_net_damage(0, 100000.).is_none());
    assert!(sim.remove_agent(0));
    assert!(sim.respawn_agent(0, None));
    let bytes = sim.save_snapshot().unwrap();
    sim.load_snapshot(&bytes).unwrap();
    sim.tick();
    sim.tick();
    let lua = sim.lua().unwrap();
    assert_eq!(eval_str(lua, "return demo.death_ids"), "nil:nil ");
    assert_eq!(eval_str(lua, "return demo.death_key"), "2:1:0:1:0");
    assert!(sim.agent_alive(0));
    let bytes = sim.save_snapshot().unwrap();
    sim.load_snapshot(&bytes).unwrap();
    sim.tick();
    assert_eq!(eval_i64(sim.lua().unwrap(), "return demo.deaths"), 0);
}

#[test]
fn due_timers_share_one_slot_with_the_heartbeat_and_reject_overflow() {
    let vfs = TempVfs::new("timer_fair");
    vfs.write_module("timers", TIMER_MODULE);
    let mut lua = LuaBridge::open(&vfs.root_string(), "timers", 1, 1, 60).unwrap();
    assert!(lua.arm_timer("a", 0., true, 0));
    assert!(lua.arm_timer("b", 0., true, 0));
    for tick in 1..=8 {
        lua.reset_event_budget();
        lua.begin_tick(tick);
        lua.queue_timers(tick);
        lua.flush_and_dispatch();
    }
    assert_eq!(eval_str(&lua, "return timers.fired"), "a b a b ");
    assert_eq!(lua.sim_tick_events, 4);
    for _ in 0..1000 {
        lua.arm_timer("x", 0., false, 8);
    }
    assert_eq!(lua.pending_timers(), 512);
    assert_eq!(lua.timers_rejected, 490);
    for tick in 9..=1040 {
        lua.reset_event_budget();
        lua.begin_tick(tick);
        lua.queue_timers(tick);
        lua.flush_and_dispatch();
    }
    assert_eq!(lua.pending_timers(), 2);
}

#[test]
fn late_repeating_timer_skips_missed_deadlines_without_drift() {
    let vfs = TempVfs::new("timer_repeat");
    vfs.write_module("timers", "local m = {}\nreturn m\n");
    // hz 4 keeps the delays exact in binary floating point: 1.25 s = 5 ticks.
    let mut bridge = LuaBridge::open(&vfs.root_string(), "timers", 64, 0, 4).expect("lua bridge");
    assert!(bridge.arm_timer("r", 1.25, true, 0));
    assert_eq!(bridge.pending_timers(), 1);

    // The timer was due at tick 5 but the VM only services it at tick 10.
    bridge.reset_event_budget();
    bridge.queue_timers(11);
    assert_eq!(bridge.timer_events, 1, "the late timer fires once");

    // S3: a fixed schedule (due 5, 10, 15, ...) would fire again at 10.
    bridge.reset_event_budget();
    bridge.queue_timers(11);
    assert_eq!(
        bridge.timer_events, 1,
        "S3: no second fire at the old due tick 10"
    );
    bridge.reset_event_budget();
    bridge.queue_timers(14);
    assert_eq!(bridge.timer_events, 1);
    bridge.reset_event_budget();
    bridge.queue_timers(15);
    assert_eq!(
        bridge.timer_events, 2,
        "the next fire stays on tick 15 even after servicing at tick 11"
    );
}

#[test]
fn one_shot_timers_run_in_deadline_order() {
    let vfs = TempVfs::new("timer_oneshot");
    vfs.write_module("timers", TIMER_MODULE);
    let mut bridge = LuaBridge::open(&vfs.root_string(), "timers", 64, 0, 4).expect("lua bridge");
    // hz 4: 0.25 s = 1 tick, 0.5 s = 2 ticks, 1.25 s = 5 ticks.
    assert!(bridge.arm_timer("r", 1.25, true, 0)); // due tick 5
    assert!(bridge.arm_timer("a", 0.5, false, 0)); // due tick 2 (middle)
    assert!(bridge.arm_timer("b", 0.25, false, 0)); // due tick 1 (earliest, last)
    assert_eq!(bridge.pending_timers(), 3);

    bridge.reset_event_budget();
    bridge.queue_timers(2);
    assert_eq!(bridge.timer_events, 2, "both one-shots fired");
    assert_eq!(
        bridge.pending_timers(),
        1,
        "the one-shots are gone from the middle, the repeating timer stays"
    );
    bridge.flush_and_dispatch();
    assert_eq!(
        eval_str(&bridge, "return timers.fired"),
        "b a "
    );
    bridge.reset_event_budget();
    bridge.queue_timers(5);
    assert_eq!(
        bridge.timer_events, 3,
        "the remaining repeating timer still fires at its due tick"
    );
}
