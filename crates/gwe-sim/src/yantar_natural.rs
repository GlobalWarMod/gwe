//! Content probe. Never give the task, set an info portion or invent a wave.
use super::*;
use gwe_alife::{AlifeConfig, AlifeWorld, LevelDataset, SquadSpec, TerrainSpec};

#[test]
#[ignore = "requires GWE_ORDER_TRAVEL_ROOT with Yantar, all.spawn and GW campaign resources"]
fn yantar_natural_start_probe() {
    let root = std::env::var("GWE_ORDER_TRAVEL_ROOT").unwrap();
    let assets = gwe_assets::AssetRoot::open(&root).unwrap();
    let data = LevelDataset::load(&assets, "l08_yantar").unwrap();
    let global = gwe_alife::SpawnFile::load_all_spawn_file(
        &std::path::Path::new(&root).join("gamedata/spawns/all.spawn"),
    )
    .unwrap();
    let config = assets
        .read_text("configs/misc/simulations/default.ltx")
        .unwrap();
    let mut roster = Vec::new();
    let mut terrains = Vec::new();
    let mut group = None;
    for line in config.lines().map(|l| l.split(';').next().unwrap().trim()) {
        if line.starts_with('[') {
            group = None;
            let name = line.trim_matches(['[', ']']);
            if !name.starts_with("yan_") {
                continue;
            }
            let Some(anchor) = data.spawn.objects.iter().find(|o| o.name == name) else {
                eprintln!("Yantar unplaced={name}");
                continue;
            };
            let pos = anchor.position;
            let vertex = data
                .graph
                .nearest_vertex(pos, data.routing_level_id())
                .unwrap();
            terrains.push(TerrainSpec {
                name: name.into(),
                position: pos,
                vertex,
                capacity: 32,
                synthetic: false,
            });
            group = Some(vertex);
        } else if let Some(vertex) = group {
            if line.is_empty() {
                continue;
            }
            let (section, value) = line.split_once('=').unwrap();
            let (count, _) = value.split_once(',').unwrap();
            for _ in 0..count.trim().parse::<usize>().unwrap() {
                roster.push((section.trim(), vertex));
            }
        }
    }
    assert!(terrains.iter().any(|t| t.name == "yan_ecolog_bunker"));
    assert!(
        roster
            .iter()
            .any(|(s, _)| *s == "zombied_sim_squad_advanced")
    );
    assert!(roster.iter().any(|(s, _)| *s == "ecolog_sim_squad_leader"));
    let mut missing = vec![];
    for i in 1..=9 {
        let id = format!("yan_faction_base_defense_zombi_in_sci_base{i}");
        if !data
            .squad_defs
            .defs
            .iter()
            .any(|d| d.section == id || d.story_id.as_ref() == Some(&id))
            && !data
                .spawn
                .objects
                .iter()
                .chain(global.objects.iter())
                .any(|o| o.name == id || o.section == id)
        {
            missing.push(id);
        }
    }
    eprintln!(
        "Yantar roster={roster:?} templates={} missing={missing:?}",
        data.squad_defs.defs.len()
    );
    let mut cfg = AlifeConfig::default();
    cfg.path_capacity = data.graph.vertex_count();
    cfg.online_radius = 1000.;
    let mut world = AlifeWorld::new(data.graph, cfg);
    for terrain in terrains {
        world.add_terrain(terrain);
    }
    for &(name, vertex) in &roster {
        let def = data
            .squad_defs
            .defs
            .iter()
            .find(|d| d.section == name)
            .unwrap_or_else(|| panic!("missing squad {name}"));
        eprintln!("Yantar {name} {:?} {}", def.npc, def.faction);
        world.add_squad(SquadSpec {
            faction: def.faction.clone(),
            member_count: def.typical_members(),
            start_vertex: vertex,
            speed: 1.5,
        });
    }
    world.set_jobs_enabled(true);
    let mut sim = WorldSim::new(&SimConfig {
        root,
        level: "l08_yantar".into(),
        agents: 64,
        hz: 60,
        alife: true,
        alife_rate: 10,
        alife_squads: roster.len(),
        lua_module: Some("gwe_campaign".into()),
        lua_tick_interval: 1,
        ..Default::default()
    })
    .unwrap();
    // Use real roster specs in the test in place of the benchmark population.
    sim.alife.as_mut().unwrap().world = world;
    // Third day, noon. Epoch selection does not simulate two elapsed days.
    sim.configure_campaign_clock(60 * 3_600_000, 1).unwrap();
    let mut seen = false;
    for _ in 0..1800 {
        sim.tick();
        let lua = sim.lua().unwrap();
        assert_eq!(lua.events_failed, 0);
        seen |= lua.api.dialogs().has_info("faction_base_defense_active");
    }
    let bridge = sim.alife().unwrap();
    eprintln!(
        "Yantar steps={} online={} bound={} active={seen}",
        bridge.steps, bridge.online_squads_last, bridge.bound_agents
    );
    assert!(bridge.bound_agents > 0);
    sim.lua().unwrap().api.eval(r#"
        assert(event_bus.callback_errors() == 0)
        assert(not task_manager.get_task_manager().task_info.faction_base_defense or has_alife_info("faction_base_defense_active"))
    "#).unwrap();
    // Current GW intentionally has no legacy wave roster. Never issue an
    // impossible defense objective to the regular ecolog/zombied population.
    if missing.len() == 9 {
        assert!(!seen, "orphan defense started without any story squads");
    }
}
