//! Plan 63/W4: logical smart-terrain capacity must not size a physical
//! reservation; oversized requests/sums are refused before allocation.

use gwe_alife::{
    load_level_terrains, AlifeConfig, AlifeWorld, GameGraph, SmartTerrainDef, SquadSpec,
    SquadState, TerrainSpec, DEFAULT_MAX_POPULATION, MAX_ALIFE_AGENTS, MAX_ALIFE_SQUADS,
};

fn line_graph() -> GameGraph {
    let positions = [
        [0.0, 0.0, 0.0],
        [10.0, 0.0, 0.0],
        [20.0, 0.0, 0.0],
        [30.0, 0.0, 0.0],
    ];
    let mut edges = Vec::new();
    for i in 0..3u32 {
        edges.push((i, i + 1, 10.0));
        edges.push((i + 1, i, 10.0));
    }
    GameGraph::from_edges(0, "line", &positions, &edges).expect("line graph")
}

fn terrain(name: &str, vertex: u32, capacity: u32) -> TerrainSpec {
    TerrainSpec {
        name: name.to_string(),
        position: [vertex as f32 * 10.0, 0.0, 0.0],
        vertex,
        capacity,
        synthetic: false,
    }
}

fn squad(faction: &str, member_count: u32, start_vertex: u32, speed: f32) -> SquadSpec {
    SquadSpec {
        faction: faction.to_string(),
        member_count,
        start_vertex,
        speed,
    }
}

fn config() -> AlifeConfig {
    AlifeConfig {
        dwell_time: 1.0,
        idle_retry_time: 0.5,
        default_speed: 10.0,
        online_radius: 0.0,
        path_capacity: 0,
    }
}

#[test]
fn huge_logical_capacity_reserves_nothing_and_two_squads_tick() {
    let mut world = AlifeWorld::new(line_graph(), config());
    let huge = world.add_terrain(terrain("huge", 2, u32::MAX));
    let terrain_ref = world.terrain(huge).unwrap();
    assert_eq!(terrain_ref.capacity, u32::MAX);
    // The occupying-squad list is lazy: no physical reserve from the logical
    // capacity (previously u32::MAX * 4 bytes = 16 GiB requested here).
    assert_eq!(terrain_ref.squads.capacity(), 0);
    assert!(terrain_ref.squads.is_empty());

    let a = world.add_squad(squad("stalker", 4, 0, 10.0));
    let b = world.add_squad(squad("bandit", 4, 0, 10.0));
    assert_eq!(world.total_agents(), 8);
    // The huge capacity never overflows free capacity arithmetic.
    assert_eq!(
        world.terrain(huge).unwrap().free_capacity(),
        u32::MAX
    );
    for _ in 0..10 {
        world.tick(0.1);
    }
    let t = world.terrain(huge).unwrap();
    assert!(t.occupants <= t.capacity);
    assert!(u64::from(t.occupants) + u64::from(t.reserved) <= u64::from(t.capacity));
    assert!(t.squads.capacity() <= 4, "list grew to actual occupants only");
    assert_eq!(world.total_agents(), 8);
    assert!(world.squad(a).is_some());
    assert!(world.squad(b).is_some());
}

#[test]
fn big_member_count_is_refused_before_allocating() {
    let mut world = AlifeWorld::new(line_graph(), config());
    world.add_terrain(terrain("t", 2, 10));
    // Above the agent limit: panics on the assert before building the member
    // list, so no multi-gigabyte `members` vector is requested.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        world.add_squad(squad("stalker", MAX_ALIFE_AGENTS + 1, 0, 10.0));
    }));
    assert!(result.is_err(), "oversized squad must be refused");
    // A member id space overflow is also refused.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        world.add_squad(squad("stalker", u32::MAX, 0, 10.0));
    }));
    assert!(result.is_err());
    assert_eq!(world.total_agents(), 0);
    assert!(world.squads().is_empty());
    // The limits are constants the caller can query.
    assert_eq!(MAX_ALIFE_SQUADS, 1_000_000);
}

#[test]
fn per_squad_path_reservation_is_clamped_to_the_graph() {
    let mut world = AlifeWorld::new(
        line_graph(),
        AlifeConfig {
            path_capacity: usize::MAX,
            ..config()
        },
    );
    world.add_terrain(terrain("t", 2, 10));
    let id = world.add_squad(squad("stalker", 2, 0, 10.0));
    let s = world.squad(id).unwrap();
    // A shortest path never has more vertices than the 4-vertex graph: the
    // reservation is clamped instead of requesting `usize::MAX` entries.
    assert!(s.path.capacity() <= 4, "path capacity {}", s.path.capacity());
}

#[test]
fn import_state_rejects_oversized_path_config_and_capacity_overflow() {
    let mut world = AlifeWorld::new(line_graph(), config());
    world.add_terrain(terrain("t0", 2, 5));
    world.add_squad(squad("stalker", 4, 0, 10.0));
    let before = world.export_state();

    // Config path_capacity above the graph vertex count.
    let mut bad = before.clone();
    bad.config.path_capacity = 5;
    assert!(world.import_state(&bad).is_err(), "path_capacity > n refused");
    assert_eq!(world.export_state(), before, "failed import keeps the world");

    // Occupancy + reservations exceeding a now-small capacity is checked in
    // u64 (no u32 wrap).
    let mut bad = before.clone();
    bad.terrains[0].capacity = u32::MAX - 10;
    bad.terrains[0].reserved = u32::MAX - 5;
    bad.terrains[0].occupants = 1;
    assert!(
        world.import_state(&bad).is_err(),
        "capacity overflow refused"
    );
    assert_eq!(world.export_state(), before);

    // A valid huge logical capacity imports without touching memory sizes.
    let mut ok = before.clone();
    ok.terrains[0].capacity = u32::MAX;
    world.import_state(&ok).expect("huge capacity state is valid");
    let restored = world.export_state();
    assert_eq!(restored.terrains[0].capacity, u32::MAX);
    assert_eq!(
        world.terrain(0).unwrap().squads.capacity(),
        restored.terrains[0].squads.capacity(),
        "import clones the tiny occupying list only"
    );
    assert!(world.terrain(0).unwrap().squads.capacity() <= 4);
}

#[test]
fn last_place_competition_keeps_occupancy_and_membership_invariants() {
    // One smart terrain with room for exactly one 3-member squad.
    let mut world = AlifeWorld::new(line_graph(), config());
    let t = world.add_terrain(terrain("only", 1, 3));
    let a = world.add_squad(squad("stalker", 3, 0, 10.0));
    let b = world.add_squad(squad("bandit", 3, 0, 10.0));
    world.tick(0.1);
    // A wins the reservation; B finds no room and retries later.
    let sa = world.squad(a).unwrap();
    let sb = world.squad(b).unwrap();
    assert_eq!(sa.state, SquadState::Moving);
    assert_eq!(sa.target, Some(t));
    assert_eq!(world.terrain(t).unwrap().reserved, 3);
    assert_eq!(sb.state, SquadState::Idle);
    assert_eq!(sb.target, None);
    assert_eq!(world.stats().target_failures, 1);
    // A arrives, occupies, dwells and leaves; B then takes the freed place.
    for _ in 0..30 {
        world.tick(0.1);
    }
    let terr = world.terrain(t).unwrap();
    assert!(terr.occupants <= terr.capacity);
    assert!(u64::from(terr.occupants) + u64::from(terr.reserved) <= u64::from(terr.capacity));
    // Membership of the terrain list matches the occupying squads.
    for &sid in &terr.squads {
        let s = world.squad(sid).unwrap();
        assert_eq!(s.state, SquadState::Occupying);
        assert_eq!(s.terrain, Some(t));
    }
    // Both squads still own their three distinct members.
    let ma = world.squad(a).unwrap().members.clone();
    let mb = world.squad(b).unwrap().members.clone();
    assert_eq!(ma.len(), 3);
    assert_eq!(mb.len(), 3);
    assert!(ma.iter().all(|m| !mb.contains(m)));
    assert_eq!(world.total_agents(), 6);
}

#[test]
fn missing_max_population_key_falls_back_to_default_capacity() {
    // A config without `max_population` parses as 0 and uses the caller
    // default (no allocation is derived from it either).
    let def = SmartTerrainDef {
        name: "spawn_only".to_string(),
        level: "factory".to_string(),
        config_path: None,
        squad_id: None,
        max_population: 0,
        respawn_params: None,
        respawn_idle: None,
        respawn_radius: None,
        exclusive_count: 0,
        sections: 0,
        position: None,
        spawn_id: None,
    };
    assert_eq!(def.capacity(DEFAULT_MAX_POPULATION), DEFAULT_MAX_POPULATION);
    assert_eq!(DEFAULT_MAX_POPULATION, 8);
    // Keep the unused-import guard honest for the loader symbol.
    let _ = load_level_terrains;
    // A huge explicit key stays a logical capacity.
    let huge = SmartTerrainDef {
        max_population: u32::MAX,
        ..def
    };
    assert_eq!(huge.capacity(DEFAULT_MAX_POPULATION), u32::MAX);
}
