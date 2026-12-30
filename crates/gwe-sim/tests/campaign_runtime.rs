//! Real simulation owner, with no synthetic preload of campaign namespaces.
use gwe_sim::sim::{SimConfig, WorldSim};

#[test]
#[ignore = "requires Factory, labx8 and the installed gwe_demo under GWE_ROOT"]
fn installed_campaign_lifecycle() {
    let root = std::env::var("GWE_ROOT").unwrap();
    let mut cfg = SimConfig {
        root,
        level: "factory".into(),
        agents: 16,
        lua_tick_interval: 1,
        hz: 60,
        ..Default::default()
    };
    let plain = WorldSim::new(&cfg).unwrap();
    assert!(plain.lua().is_none());
    drop(plain);
    cfg.lua_module = Some("gwe_demo".into());

    for level in ["factory", "labx8", "factory"] {
        cfg.level = level.into();
        let mut sim = WorldSim::new(&cfg).unwrap();
        let mut previous = None;
        for phase in 0..3 {
            let before = sim.lua().unwrap().sim_tick_events;
            let handled = || {
                sim.lua()
                    .unwrap()
                    .api
                    .eval("return gwe_demo.stats().ticks")
                    .unwrap()
                    .as_i64()
                    .unwrap()
            };
            let start = handled();
            let delivered = sim.lua().unwrap().events_delivered;
            for _ in 0..60 {
                sim.tick();
            }
            let bridge = sim.lua().unwrap();
            let api = &bridge.api;
            let scripts = [
                "_g",
                "utils",
                "db",
                "axr_main",
                "modules",
                "task_manager",
                "bind_stalker",
            ];
            let loaded: Vec<_> = scripts
                .into_iter()
                .filter(|n| api.script_namespace_loaded(n).unwrap())
                .collect();
            println!("runtime level={level} phase={phase} modules={:?} namespaces={loaded:?} ticks={} delivered={} errors={}",
                api.module_names().unwrap(),bridge.sim_tick_events-before,bridge.events_delivered-delivered,bridge.events_failed);
            assert!(loaded.is_empty());
            assert_eq!(
                api.eval("return gwe_demo.stats().ticks").unwrap().as_i64(),
                Some(start + 60)
            );
            assert_eq!(bridge.sim_tick_events - before, 60);
            assert!(bridge.events_delivered - delivered >= 60);
            assert_eq!(bridge.events_failed, 0);
            assert!(api.script_errors().unwrap().is_empty());
            assert_eq!(api.module_names().unwrap(), ["gwe_demo"]);
            if phase == 0 {
                previous = Some(sim.save_snapshot().unwrap());
            }
            if phase < 2 {
                sim.load_snapshot(previous.as_ref().unwrap()).unwrap();
            }
        }
    }
}
