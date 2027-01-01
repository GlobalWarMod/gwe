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
                "dialog_manager",
                "bind_stalker",
            ];
            let loaded: Vec<_> = scripts
                .into_iter()
                .filter(|n| api.script_namespace_loaded(n).unwrap())
                .collect();
            println!(
                "runtime level={level} phase={phase} modules={:?} namespaces={loaded:?} ticks={} delivered={} errors={}",
                api.module_names().unwrap(),
                bridge.sim_tick_events - before,
                bridge.events_delivered - delivered,
                bridge.events_failed
            );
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

#[test]
#[ignore = "requires installed campaign resources under GWE_ROOT"]
fn campaign_world() {
    let mut previous: Option<WorldSim> = None;
    for level in ["factory", "labx8", "factory"] {
        let start = std::time::Instant::now();
        let mut sim = WorldSim::new(&SimConfig {
            root: std::env::var("GWE_ROOT").unwrap(),
            level: level.into(),
            agents: 16,
            lua_module: Some("gwe_campaign".into()),
            lua_tick_interval: 1,
            hz: 60,
            ..Default::default()
        })
        .unwrap();
        let open = start.elapsed();
        let travel = previous.is_some();
        if let Some(source) = previous.take() {
            let snapshot = source.save_snapshot().unwrap();
            let t = std::time::Instant::now();
            sim.stage_campaign_from(&source, &snapshot).unwrap();
            println!("campaign stage {level} {:?}", t.elapsed());
        }
        let mut original = None;
        for phase in 0..3 {
            let api = &sim.lua().unwrap().api;
            for name in [
                "_g",
                "utils",
                "db",
                "axr_main",
                "modules",
                "bind_stalker",
                "task_manager",
                "dialog_manager",
            ] {
                assert!(api.script_namespace_loaded(name).unwrap(), "{name}");
            }
            api.eval(
                r#"
                assert(gwe_campaign.task_labels == "st_ordered_task_accept|st_ordered_task_next|st_ordered_task_query_finished|st_ordered_task_query_cancel")
                first, updates = 0, 0
                assert(event_bus.callback_errors() == 0)
                assert(event_bus.callback_count("actor_on_first_update") >= 1)
                RegisterScriptCallback("actor_on_first_update", function() first = first + 1 end)
                RegisterScriptCallback("actor_on_update", function() updates = updates + 1 end)
            "#,
            )
            .unwrap();
            if phase == 0 && !travel {
                api.eval(
                    r#"
                    local id = "simulation_task_1"
                    local task = task_objects.CGeneralTask(id)
                    assert(task and task.title ~= "TITLE_DOESNT_EXIST", "missing task definition")
                    task:give_task()
                    assert(task.t == db.actor:get_task(id, true))
                    task.stage = 2
                    task_manager.get_task_manager().task_info[id] = task
                "#,
                )
                .unwrap();
                api.eval("gw_tasks.load_state({gw_tasks={probe={stage=3, data={count=42}}}})")
                    .unwrap();
            } else {
                api.eval("local t = task_manager.get_task_manager().task_info.simulation_task_1 assert(t.stage == 2 and t.t:get_id() == t.id and t.t == db.actor:get_task(t.id) and db.actor:is_active_task(t.t))").unwrap();
                api.eval("local s = {} task_manager.save_state(s) assert(s.gw_tasks.probe.stage == 3 and s.gw_tasks.probe.data.count == 42)").unwrap();
            }
            let t = std::time::Instant::now();
            for _ in 0..60 {
                sim.tick();
            }
            let elapsed = t.elapsed();
            let bridge = sim.lua().unwrap();
            assert_eq!(bridge.events_failed, 0);
            bridge
                .api
                .eval("assert(first == 1 and updates == 60 and task_manager.get_task_manager().task_info.simulation_task_1.check_time and gwe_campaign.events.actor_on_update.dispatches == 60 and gwe_campaign.events.actor_on_update.delivered >= 60)")
                .unwrap();
            assert_eq!(bridge.api.script_errors().unwrap(), Vec::<String>::new());
            println!("campaign {level} phase={phase} open={open:?} ticks60={elapsed:?}");
            if phase == 0 {
                let t = std::time::Instant::now();
                original = Some(sim.save_snapshot().unwrap());
                println!("campaign save {level} {:?}", t.elapsed());
            }
            if phase < 2 {
                let t = std::time::Instant::now();
                sim.load_snapshot(original.as_ref().unwrap()).unwrap();
                println!("campaign restore {level} {:?}", t.elapsed());
            }
        }
        previous = Some(sim);
    }
}

#[test]
#[ignore = "requires installed GW campaign, Factory and LabX8 under GWE_ROOT"]
fn campaign_quest_with_offline_squad_round_trip() {
    let factory = SimConfig {
        root: std::env::var("GWE_ROOT").unwrap(),
        level: "factory".into(),
        agents: 64,
        alife: true,
        alife_squads: 32,
        alife_rate: 30,
        combat: true,
        hz: 60,
        lua_module: Some("gwe_campaign".into()),
        lua_tick_interval: 1,
        ..Default::default()
    };
    let lab = SimConfig {
        level: "labx8".into(),
        ..factory.clone()
    };
    let check_quest = |sim: &WorldSim, completed: bool| {
        let lua = sim.lua().unwrap();
        lua.api
            .eval(&format!(
                r#"
                local id = "main_5_search_labx8"
                local tasks = task_manager.get_task_manager().task_info
                local entry = tasks[id]
                local actor_task = db.actor:get_task(id)
                local completed = {completed}
                assert(has_alife_info(id.."_task_done") == completed)
                assert(db.actor:character_rank() == (completed and 50 or 0))
                assert(db.actor:character_reputation() == (completed and 100 or 0))
                if completed then
                    assert(not entry and not actor_task)
                else
                    assert(entry and entry.t == actor_task and db.actor:is_active_task(actor_task))
                    assert(entry.current_title == "st_main_5_search_labx8_name")
                    assert(entry.last_check_task == nil)
                end
                local count = 0
                for _, other in pairs(tasks) do
                    if other.t and other.t:get_id() == id then count = count + 1 end
                end
                assert(count == (completed and 0 or 1), tostring(count))
                assert(event_bus.callback_errors() == 0)
                "#
            ))
            .unwrap();
        assert!(lua.api.script_errors().unwrap().is_empty());
        assert_eq!(lua.events_failed, 0);
        assert_eq!(lua.commands_move_to, 0, "Lua must not issue movement orders");
        assert_eq!(lua.commands_set_goal, 0, "Lua must not set NPC goals");
        assert_eq!(
            lua.commands_over_budget, 0,
            "Lua commands must all be observed"
        );
    };

    let mut origin = WorldSim::new(&factory).unwrap();
    origin.tick();
    origin
        .lua()
        .unwrap()
        .api
        .eval(r#"xr_effects.give_task(db.actor, db.actor, {"main_5_search_labx8"})"#)
        .unwrap();
    for _ in 0..119 {
        origin.tick();
    }
    check_quest(&origin, false);
    let alife = origin.alife().unwrap();
    assert!(
        alife.orders_issued > 0,
        "Rust should issue online squad orders"
    );
    let strategic_state = alife.world.export_state();
    let orders_issued = alife.orders_issued;
    let saved = origin.save_snapshot().unwrap();
    origin.load_snapshot(&saved).unwrap();
    check_quest(&origin, false);
    assert_eq!(
        origin.alife().unwrap().world.export_state(),
        strategic_state
    );
    assert_eq!(origin.alife().unwrap().orders_issued, orders_issued);

    let archive = origin.append_travel_snapshot(None, Vec::new(), 0).unwrap();
    let mut away = WorldSim::new(&lab).unwrap();
    away.align_travel_clock(&origin).unwrap();
    away.stage_campaign_from(&origin, &archive).unwrap();
    check_quest(&away, false);
    drop(origin);

    for _ in 0..300 {
        away.tick();
    }
    check_quest(&away, false);
    let documents = "main_story_5_lab_x8_documents";
    let api = &away.lua().unwrap().api;
    api.eval("assert(level.name() == 'labx8' and system_ini():section_exist('main_story_5_lab_x8_documents'))")
        .unwrap();
    assert_eq!(api.inventory().add(documents, 1), 1);

    // Restore with the document already picked up but before the task update.
    let pending = away.save_snapshot().unwrap();
    // The regular task timer must succeed even without a reload resetting it.
    // GW throttles check_task with time_global (host milliseconds, 500–1000 ms).
    let start = std::time::Instant::now();
    while !away.lua().unwrap().api.dialogs().has_info("main_5_search_labx8_task_done") {
        assert!(start.elapsed() < std::time::Duration::from_secs(3), "story objective timed out");
        std::thread::sleep(std::time::Duration::from_millis(16));
        away.tick();
        assert_eq!(away.lua().unwrap().events_failed, 0);
    }
    println!("LabX8 live callback after {:?}", start.elapsed());
    check_quest(&away, true);
    away.load_snapshot(&pending).unwrap();
    assert_eq!(away.lua().unwrap().api.inventory().count(documents), 1);
    check_quest(&away, false);
    away.tick();
    check_quest(&away, true);
    let away_archive = away.append_travel_snapshot(None, Vec::new(), 0).unwrap();

    let mut returned = WorldSim::from_snapshot(&factory, &archive).unwrap();
    check_quest(&returned, false);
    let before = returned.alife().unwrap().world.squads().to_vec();
    let debt = returned
        .offline_ticks_until(away.campaign_time().unwrap())
        .unwrap();
    assert_eq!(debt, 301);
    returned.advance_offline(debt).unwrap();
    let alife = returned.alife().unwrap();
    assert!(
        alife.offline_moves > 0,
        "unloaded Factory should advance squads"
    );
    assert_eq!(alife.world.squads().len(), before.len());
    let moved = alife
        .world
        .squads()
        .iter()
        .zip(&before)
        .find(|(now, then)| !now.online && !then.online && now.position != then.position)
        .expect("an offline squad should move during catch-up");
    let squad_id = moved.0.id;
    assert_eq!(moved.0.id, moved.1.id);
    assert_eq!(moved.0.members, moved.1.members);
    assert!(
        (0..returned.agent_count()).all(|slot| returned.agent_squad(slot) != Some(squad_id)),
        "offline squad must not have a second online representation"
    );
    assert_eq!(
        alife.squad_orders
            .get(squad_id as usize)
            .copied()
            .unwrap_or(0),
        0
    );
    let caught_up = alife.world.export_state();
    check_quest(&returned, false);

    returned.align_travel_clock(&away).unwrap();
    returned.stage_campaign_from(&away, &away_archive).unwrap();
    assert_eq!(returned.alife().unwrap().world.export_state(), caught_up);
    check_quest(&returned, true);
    assert_eq!(returned.lua().unwrap().api.inventory().count(documents), 1);
    let finished = returned.save_snapshot().unwrap();
    returned.load_snapshot(&finished).unwrap();
    returned.tick();
    check_quest(&returned, true);
}

#[test]
#[ignore = "requires installed campaign and samples/campaign overlay under GWE_ROOT"]
fn campaign_dialog_delivery() {
    let mut sim = WorldSim::new(&SimConfig {
        root: std::env::var("GWE_ROOT").unwrap(),
        level: "factory".into(),
        agents: 16,
        lua_module: Some("gwe_campaign".into()),
        lua_tick_interval: 1,
        hz: 60,
        ..Default::default()
    })
    .unwrap();
    sim.tick();
    let api = &sim.lua().unwrap().api;
    let initial = api.inventory().money();
    api.eval(
        r#"
        local d = gwe.dialogs
        assert(d.open("gwe_supply"))
        assert(d.select(0))
        d.close()
        assert(d.open("gwe_supply"))
        assert(not d.select(1))
        d.close()
    "#,
    )
    .unwrap();
    for phase in 0..3 {
        let start = std::time::Instant::now();
        let snapshot = sim.save_snapshot().unwrap();
        sim.load_snapshot(&snapshot).unwrap();
        sim.tick();
        println!(
            "delivery phase={phase} roundtrip+tick {:?}",
            start.elapsed()
        );
        let bridge = sim.lua().unwrap();
        assert_eq!(bridge.events_failed, 0);
        let api = &bridge.api;
        let entry = api
            .dialogs()
            .quest_journal(None)
            .into_iter()
            .find(|q| q.id == "gwe_supply")
            .unwrap();
        assert_eq!(entry.ready, phase == 1);
        assert_eq!(entry.stage, if phase == 2 { "completed" } else { "active" });
        assert_eq!(
            api.inventory().money(),
            initial + if phase == 2 { 500 } else { 0 }
        );
        assert_eq!(api.inventory().count("bandage"), u32::from(phase == 1));
        match phase {
            0 => {
                api.eval("assert(gwe.dialogs.open('gwe_supply')) assert(gwe.dialogs.select(3)) gwe.dialogs.close()").unwrap();
            }
            1 => {
                api.eval("assert(gwe.dialogs.open('gwe_supply')) assert(gwe.dialogs.select(1))")
                    .unwrap();
            }
            _ => {
                api.inventory().add("bandage", 1);
                api.eval("assert(gwe.dialogs.open('gwe_supply')) assert(not gwe.dialogs.select(3)) assert(not gwe.dialogs.select(0)) assert(not gwe.dialogs.select(1)) assert(not gwe.quests.turn_in('gwe_supply'))").unwrap();
                assert_eq!(api.inventory().money(), initial + 500);
                assert_eq!(api.inventory().count("bandage"), 1);
            }
        }
        assert!(api.script_errors().unwrap().is_empty());
    }
}

#[test]
#[ignore = "requires GWE_ORDER_TRAVEL_ROOT with Yantar and campaign Lua"]
fn campaign_defense_real_manager() {
    let mut sim = WorldSim::new(&SimConfig {
        root: std::env::var("GWE_ORDER_TRAVEL_ROOT").unwrap(),
        lua_root: std::env::var("GWE_ORDER_LUA_ROOT").ok(),
        level: "l08_yantar".into(),
        agents: 16,
        lua_module: Some("gwe_campaign".into()),
        lua_tick_interval: 1,
        hz: 60,
        ..Default::default()
    })
    .unwrap();
    sim.tick();
    sim.lua()
        .unwrap()
        .api
        .eval(
            r#"
        local id = "faction_base_defense"
        local tm = task_manager.get_task_manager()
        db.actor:give_info_portion("yantar_faction_base_defense_quest_started")
        tm:give_task(id)
        local t = assert(tm.task_info[id])
        assert(has_alife_info(id.."_active"), "not active")
        local function check()
            t.check_time = nil
            t:check_task(tm)
        end
        check()
        assert(t.current_title == id.."_yantar_name", tostring(t.current_title))
        assert(not t.last_check_task)
        db.actor:set_character_rank(123)
        db.actor:set_character_reputation(-45)
    "#,
        )
        .unwrap();
    let snapshot = sim.save_snapshot().unwrap();
    let mut away = WorldSim::new(&SimConfig {
        root: std::env::var("GWE_ORDER_TRAVEL_ROOT").unwrap(),
        lua_root: std::env::var("GWE_ORDER_LUA_ROOT").ok(),
        level: "l01_escape".into(),
        agents: 16,
        lua_module: Some("gwe_campaign".into()),
        lua_tick_interval: 1,
        hz: 60,
        ..Default::default()
    })
    .unwrap();
    away.stage_campaign_from(&sim, &snapshot).unwrap();
    away.lua()
        .unwrap()
        .api
        .eval(
            r#"
        local id = "faction_base_defense"
        assert(db.actor:character_rank() == 123 and db.actor:character_reputation() == -45)
        assert(has_alife_info(id.."_active"))
        local t = assert(task_manager.get_task_manager().task_info[id])
        t.check_time = nil
        t:check_task()
        assert(t.last_check_task == "fail", tostring(t.last_check_task))
    "#,
        )
        .unwrap();
    away.tick();
    assert_eq!(away.lua().unwrap().events_failed, 0);
    away.lua()
        .unwrap()
        .api
        .eval(
            r#"
        assert(not has_alife_info("faction_base_defense_active"))
        assert(not db.actor:get_task("faction_base_defense"))
    "#,
        )
        .unwrap();
    sim.lua()
        .unwrap()
        .api
        .eval(
            r#"
        local id = "faction_base_defense"
        local t = assert(task_manager.get_task_manager().task_info[id])
        local function check()
            t.check_time = nil
            t:check_task()
        end
        db.actor:give_info_portion(id.."_enemy_killed")
        check()
        assert(has_alife_info(id.."_active"))
        db.actor:give_info_portion(id.."_2nd_enemy_killed")
        check()
        assert(t.last_check_task == "complete", tostring(t.last_check_task))
    "#,
        )
        .unwrap();
    sim.tick();
    assert_eq!(sim.lua().unwrap().events_failed, 0);
    sim.lua()
        .unwrap()
        .api
        .eval(
            r#"
        local id = "faction_base_defense"
        assert(not db.actor:get_task(id))
        assert(not has_alife_info(id.."_active"), "not completed")
    "#,
        )
        .unwrap();
}

#[test]
#[ignore = "requires installed GW campaign under GWE_ROOT"]
fn campaign_lastline_rebinds_without_reissuing() {
    let mut sim = WorldSim::new(&SimConfig {
        root: std::env::var("GWE_ROOT").unwrap(),
        level: "factory".into(),
        agents: 16,
        hz: 60,
        lua_module: Some("gwe_campaign".into()),
        lua_tick_interval: 1,
        ..Default::default()
    })
    .unwrap();
    let api = &sim.lua().unwrap().api;
    let initial = api.inventory().money();
    api.eval(
        r#"
        gw_game_state.set("sector","vs_monster")
        data_bus.set("test/volatile", true)
        data_bus.set("test/state", {1, false}, true)
        data_bus.set("test/state", {2, false})
        local t = CGameTask()
        t:set_id("gw_lastline_conquest")
        t:set_priority(123)
        assert(db.actor:give_task(t,0,true,0))
        assert(not task_manager.get_task_manager().task_info[t:get_id()])
    "#,
    )
    .unwrap();
    for pass in 0..3 {
        if pass != 0 {
            let bytes = sim.save_snapshot().unwrap();
            sim.load_snapshot(&bytes).unwrap();
        }
        sim.tick();
        let lua = sim.lua().unwrap();
        assert_eq!(lua.events_failed, 0);
        let api = &lua.api;
        api.eval(
            r#"
            assert(gw_game_state.sector_faction()=="monster")
            local t = assert(db.actor:get_task("gw_lastline_conquest"))
            assert(db.actor:is_active_task(t) and t:get_priority()==123)
            local tasks = task_manager.get_task_manager().task_info
            assert(tasks[t:get_id()].t == t)
            local n = 0
            for _, row in pairs(tasks) do if row.t == t then n=n+1 end end
            assert(n==1)
            local a=data_bus.get("test/state")
            assert(a[1]==2 and a[2]==false)
            a[1]=0
            assert(data_bus.get("test/state")[1]==2)
            assert(event_bus.callback_errors()==0)
        "#,
        )
        .unwrap();
        if pass > 0 {
            api.eval("assert(not data_bus.has('test/volatile'))")
                .unwrap();
        }
        assert_eq!(api.inventory().money(), initial);
    }
}
