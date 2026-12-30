//! A separate UI journal must survive replacement of the campaign VM.
use gwe_lua_api::{SharedDialogs, SharedInventory};
use gwe_sim::sim::{SimConfig, WorldSim};

#[test]
#[ignore = "requires installed GW campaign and Factory"]
fn campaign_ui_journal_survives_sim_reload() {
    let root = std::env::var("GWE_ROOT").unwrap();
    let inv = SharedInventory::empty();
    let ui = SharedDialogs::from_root(&root, inv.clone());
    let mut sim = WorldSim::new(&SimConfig {
        root,
        level: "factory".into(),
        agents: 16,
        lua_module: Some("gwe_campaign".into()),
        lua_tick_interval: 1,
        hz: 60,
        ..Default::default()
    })
    .unwrap();
    sim.lua().unwrap().api.dialogs().bind_campaign_journal(&ui);
    sim.tick();
    ui.advance_quest_clock(Some(2000));
    let giver = Some(("factory", 1, 1));
    ui.bind_supply_giver(giver, "stalker");
    ui.open("gwe_dynamic").unwrap();
    let (id, item, count, reward, _) = ui.live_delivery().unwrap();
    assert_eq!(id, "simulation_task_1");
    ui.select(0).unwrap();
    ui.close();
    // Saving between UI acceptance and the next simulation tick is legal.
    let early = sim.save_snapshot().unwrap();
    sim.load_snapshot(&early).unwrap();
    for pass in 0..2 {
        if pass == 1 {
            let bytes = sim.save_snapshot().unwrap();
            sim.load_snapshot(&bytes).unwrap();
        }
        for _ in 0..65 {
            sim.tick();
        }
        sim.lua()
            .unwrap()
            .api
            .eval(
                r#"
            local task = task_manager.get_task_manager().task_info.simulation_task_1
            assert(task and task.t and task.t == db.actor:get_task("simulation_task_1"))
            assert(gwe.quests.journal()[1].stage == "active")
        "#,
            )
            .unwrap();
    }
    inv.add(&item, count);
    ui.bind_supply_giver(giver, "stalker");
    ui.open("gwe_dynamic").unwrap();
    let money = inv.money();
    ui.select(1).unwrap();
    for _ in 0..65 {
        sim.tick();
    }
    sim.lua()
        .unwrap()
        .api
        .eval(
            r#"
        assert(gwe.quests.journal()[1].stage == "completed")
        assert(not db.actor:get_task("simulation_task_1"))
    "#,
        )
        .unwrap();
    assert_eq!(inv.money(), money + i64::from(reward));
    assert_eq!(inv.count(&item), 0);

    for (number, community) in [
        (2, "freedom"),
        (3, "stalker"),
        (4, "stalker"),
        (5, "stalker"),
        (6, "dolg"),
        (11, "stalker"),
        (12, "stalker"),
        (13, "bandit"),
        (14, "army"),
        (15, "army"),
        (16, "bandit"),
        (17, "army"),
        (18, "killer"),
    ] {
        let id = format!("simulation_task_{number}");
        ui.bind_campaign_giver(giver, community, &[("bandit", 9, 2), ("stalker", 10, 1)]);
        ui.open("gwe_dynamic").unwrap();
        for _ in 0..14 {
            if ui.live_delivery().unwrap().0 == id {
                break;
            }
            ui.select(3).unwrap();
        }
        assert_eq!(ui.live_delivery().unwrap().0, id);
        ui.select(0).unwrap();
        for _ in 0..12 {
            sim.tick();
        }
        sim.lua()
            .unwrap()
            .api
            .eval(&format!(
                r#"
            local item = assert(task_manager.get_task_manager().task_info.{id}, "{id}")
            assert(item.t == db.actor:get_task("{id}") and item.task_giver_id == 1)
        "#
            ))
            .unwrap();
        if number % 2 == 0 {
            ui.open("gwe_dynamic").unwrap();
            ui.select(4).unwrap();
        } else {
            ui.observe_quest_actor_deaths("factory", &[(1, 1)]);
        }
        for _ in 0..12 {
            sim.tick();
        }
        sim.lua()
            .unwrap()
            .api
            .eval(&format!("assert(not db.actor:get_task('{id}'))"))
            .unwrap();
        assert_eq!(inv.money(), money + i64::from(reward));
    }
}
