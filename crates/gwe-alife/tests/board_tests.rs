//! Wave 18C (D24 item 5): simulation board, terrain purposes and derived squad
//! jobs (`SimBoard`, `SquadJob`, `TerrainPurpose`) on synthetic graphs.

use gwe_alife::{
    job_for_terrain, AlifeConfig, AlifeWorld, GameGraph, SimBoard, SquadJob, SquadSpec,
    SquadState, TerrainPurpose, TerrainSpec,
};

/// Four vertices on a line: 0 (x=0) - 1 (x=10) - 2 (x=20) - 3 (x=30).
fn line_graph() -> GameGraph {
    let positions = [[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [20.0, 0.0, 0.0], [30.0, 0.0, 0.0]];
    let mut edges = Vec::new();
    for i in 0..3u32 {
        edges.push((i, i + 1, 10.0));
        edges.push((i + 1, i, 10.0));
    }
    GameGraph::from_edges(0, "line", &positions, &edges).expect("line graph")
}

fn terrain(name: &str, vertex: u32, capacity: u32, position: [f32; 3]) -> TerrainSpec {
    TerrainSpec {
        name: name.to_string(),
        position,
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

fn config(dwell_time: f32) -> AlifeConfig {
    AlifeConfig {
        dwell_time,
        idle_retry_time: 1.0,
        default_speed: 10.0,
        online_radius: 0.0,
        path_capacity: 0,
    }
}

#[test]
fn board_registers_terrains_with_derived_purposes() {
    let mut world = AlifeWorld::new(line_graph(), config(2.0));
    let t0 = world.add_terrain(terrain("esc_bar_base", 1, 5, [10.0, 0.0, 0.0]));
    let t1 = world.add_terrain(terrain("army_camp", 2, 6, [20.0, 0.0, 0.0]));
    let t2 = world.add_terrain(terrain("mlz_blokpost", 3, 3, [30.0, 0.0, 0.0]));
    let t3 = world.add_terrain(terrain("lx8_smart_terrain", 0, 4, [0.0, 0.0, 0.0]));
    assert_eq!((t0, t1, t2, t3), (0, 1, 2, 3));

    let board = world.board();
    assert_eq!(board.len(), 4);
    assert_eq!(board.purpose(t0), TerrainPurpose::Trade);
    assert_eq!(board.purpose(t1), TerrainPurpose::Rest);
    assert_eq!(board.purpose(t2), TerrainPurpose::Outpost);
    assert_eq!(board.purpose(t3), TerrainPurpose::Generic);
    let s = world.board_stats();
    assert_eq!(s.terrains, 4);
    assert_eq!((s.trade, s.rest, s.outpost, s.generic), (1, 1, 1, 1));
    assert_eq!(s.synthetic, 0);
    assert_eq!(s.capacity, 18);

    // A purpose override changes the derived job of a squad heading there.
    assert!(world.set_terrain_purpose(t3, TerrainPurpose::Trade));
    assert_eq!(world.board().purpose(t3), TerrainPurpose::Trade);
    assert!(!world.set_terrain_purpose(99, TerrainPurpose::Rest));
}

#[test]
fn jobs_disabled_by_default_keeps_the_legacy_dwell() {
    let mut world = AlifeWorld::new(line_graph(), config(2.0));
    world.add_terrain(terrain("esc_bar_base", 2, 8, [20.0, 0.0, 0.0]));
    world.add_squad(squad("stalker", 4, 0, 10.0));
    assert!(!world.jobs_enabled());
    // Tick 1: target selected; tick 2: arrives (20 m at 10 m/s).
    world.tick(1.0);
    assert_eq!(world.squad(0).unwrap().state, SquadState::Moving);
    // Ticks 2-3: 20 m at 10 m/s -> arrives on tick 3.
    world.tick(1.0);
    assert_eq!(world.squad(0).unwrap().state, SquadState::Moving);
    world.tick(1.0);
    let s = world.squad(0).unwrap();
    assert_eq!(s.state, SquadState::Occupying);
    assert_eq!(s.dwell_remaining, 2.0, "legacy dwell is the configured dwell_time");
}

#[test]
fn jobs_drive_the_dwell_and_change_with_the_state() {
    let mut world = AlifeWorld::new(line_graph(), config(2.0));
    world.set_jobs_enabled(true);
    // Trade terrain (1.5x dwell) at vertex 2; squad id 0 starts at vertex 0.
    world.add_terrain(terrain("esc_bar_base", 2, 8, [20.0, 0.0, 0.0]));
    let id = world.add_squad(squad("stalker", 4, 0, 10.0));
    assert_eq!(id, 0);
    assert_eq!(world.squad_leader(id), Some(0));
    assert_eq!(world.squad_job(id), SquadJob::Idle, "idle squad has no job");
    assert_eq!(world.squad_job_counts(), [1, 0, 0, 0, 0]);

    // Tick 1: target picked -> the job is already the destination job.
    world.tick(1.0);
    assert_eq!(world.squad(0).unwrap().state, SquadState::Moving);
    assert_eq!(world.squad_job(id), SquadJob::Trade);
    assert_eq!(world.squad_job_counts(), [0, 0, 0, 0, 1]);

    // Tick 2: 10 m along the route (still moving); tick 3: arrives,
    // dwell = dwell_time * 1.5 = 3.0 s.
    world.tick(1.0);
    assert_eq!(world.squad(0).unwrap().state, SquadState::Moving);
    assert_eq!(world.squad_job(id), SquadJob::Trade);
    world.tick(1.0);
    let s = world.squad(0).unwrap();
    assert_eq!(s.state, SquadState::Occupying);
    assert_eq!(world.squad_job(id), SquadJob::Trade);
    assert!((s.dwell_remaining - 3.0).abs() < 1e-6, "dwell {}", s.dwell_remaining);
    assert_eq!(
        job_for_terrain(TerrainPurpose::Trade, id, 0),
        SquadJob::Trade
    );

    // Dwell 3 s expires after 3 more 1 s ticks -> idle again, job back to Idle.
    world.tick(1.0);
    assert_eq!(world.squad_job(id), SquadJob::Trade);
    world.tick(1.0);
    world.tick(1.0);
    assert_eq!(world.squad(0).unwrap().state, SquadState::Idle);
    assert_eq!(world.squad_job(id), SquadJob::Idle);
}

#[test]
fn jobs_of_all_kinds_are_stable_and_bounded() {
    // A world whose terrains cover every purpose; all squads must report a
    // consistent job for their destination and the counts must add up.
    let mut world = AlifeWorld::new(line_graph(), config(1.0));
    world.set_jobs_enabled(true);
    world.add_terrain(terrain("esc_bar_base", 1, 12, [10.0, 0.0, 0.0]));
    world.add_terrain(terrain("army_camp", 2, 12, [20.0, 0.0, 0.0]));
    world.add_terrain(terrain("mlz_blokpost", 3, 12, [30.0, 0.0, 0.0]));
    world.add_terrain(terrain("lx8_smart_terrain", 0, 12, [0.0, 0.0, 0.0]));
    for i in 0..8u32 {
        world.add_squad(squad("stalker", 2, i % 4, 10.0));
    }
    let mut seen_jobs = [false; SquadJob::COUNT];
    for _ in 0..40 {
        world.tick(0.5);
        let counts = world.squad_job_counts();
        assert_eq!(counts.iter().sum::<u32>(), 8, "job counts must cover all squads");
        for sq in world.squads() {
            let job = world.squad_job(sq.id);
            seen_jobs[job.index()] = true;
            match sq.state {
                SquadState::Idle => assert_eq!(job, SquadJob::Idle),
                SquadState::Moving => assert!(job != SquadJob::Idle),
                SquadState::Occupying => assert!(job != SquadJob::Idle),
            }
        }
    }
    // The run visited guard/patrol/sleep/trade and the idle gaps.
    for job in SquadJob::ALL {
        assert!(seen_jobs[job.index()], "job {} never happened", job.name());
    }
    for t in world.terrains() {
        assert!(t.occupants + t.reserved <= t.capacity);
    }
}

#[test]
fn jobs_deterministic_and_roundtrip_through_export_import() {
    let build = || {
        let mut world = AlifeWorld::new(line_graph(), config(1.0));
        world.set_jobs_enabled(true);
        world.add_terrain(terrain("esc_bar_base", 1, 8, [10.0, 0.0, 0.0]));
        world.add_terrain(terrain("army_camp", 2, 8, [20.0, 0.0, 0.0]));
        world.add_terrain(terrain("mlz_blokpost", 3, 8, [30.0, 0.0, 0.0]));
        for i in 0..6u32 {
            world.add_squad(squad("stalker", 2, i % 4, 10.0));
        }
        world
    };
    let mut a = build();
    let mut b = build();
    for _ in 0..23 {
        a.tick(0.5);
        b.tick(0.5);
    }
    let jobs_a: Vec<SquadJob> = a.squads().iter().map(|s| a.squad_job(s.id)).collect();
    let jobs_b: Vec<SquadJob> = b.squads().iter().map(|s| b.squad_job(s.id)).collect();
    assert_eq!(jobs_a, jobs_b, "same inputs -> same jobs");
    assert!(jobs_a.iter().any(|&j| j != SquadJob::Idle));

    // Export / import roundtrip: the derived jobs survive because they only
    // depend on the serialised squad state and the board (terrain names).
    let state = a.export_state();
    let mut c = build();
    c.tick(0.25);
    c.import_state(&state).expect("valid state imports");
    let jobs_c: Vec<SquadJob> = c.squads().iter().map(|s| c.squad_job(s.id)).collect();
    assert_eq!(jobs_a, jobs_c, "jobs after import");
    assert_eq!(c.export_state(), state, "roundtrip is exact");

    // Continuation stays identical, jobs included.
    for _ in 0..60 {
        a.tick(0.5);
        c.tick(0.5);
    }
    assert_eq!(a.stats(), c.stats());
    for (sa, sc) in a.squads().iter().zip(c.squads().iter()) {
        assert_eq!(sa.state, sc.state);
        assert_eq!(sa.terrain, sc.terrain);
        assert_eq!(sa.target, sc.target);
        assert_eq!(sa.path, sc.path);
        assert_eq!(sa.dwell_remaining.to_bits(), sc.dwell_remaining.to_bits());
        assert_eq!(a.squad_job(sa.id), c.squad_job(sc.id));
    }
    assert_eq!(a.board_stats(), c.board_stats());
}

#[test]
fn board_from_empty_spawn_is_empty() {
    let spawn = gwe_alife::SpawnFile::default();
    let board = SimBoard::from_spawn(&spawn);
    assert!(board.is_empty());
    assert_eq!(board.stats().terrains, 0);
    assert_eq!(board.purpose(0), TerrainPurpose::Generic);
}

#[test]
fn purpose_uses_the_entry_fallback_for_out_of_order_ids() {
    let mut board = SimBoard::new();
    // Terrain ids that do not match the entry positions (public `register`).
    board.register(7, "esc_bar_base", 4, false, TerrainPurpose::Trade);
    board.register(9, "army_camp", 4, false, TerrainPurpose::Rest);
    assert_eq!(board.purpose(7), TerrainPurpose::Trade);
    assert_eq!(board.purpose(9), TerrainPurpose::Rest);
    assert_eq!(board.purpose(0), TerrainPurpose::Generic);
    let s = board.stats();
    assert_eq!((s.trade, s.rest, s.generic), (1, 1, 0));
}
