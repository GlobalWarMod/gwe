//! Deterministic simulation tests on synthetic graphs (no game data needed).

use gwe_alife::{
    AlifeConfig, AlifeWorld, GameGraph, GraphEdge, SquadSpec, SquadState, TerrainSpec,
};

/// Four vertices on a line: 0 (x=0) - 1 (x=10) - 2 (x=20) - 3 (x=30), both
/// directions with 10 m edges.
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

#[test]
fn graph_basics_and_validation() {
    let g = line_graph();
    assert_eq!(g.vertex_count(), 4);
    assert_eq!(g.edge_count(), 6);
    assert_eq!(g.neighbors(0), &[GraphEdge { to: 1, distance: 10.0 }]);
    assert_eq!(g.neighbors(3), &[GraphEdge { to: 2, distance: 10.0 }]);
    assert_eq!(g.neighbors(9), &[]);

    // shortest_path over the line.
    let p = g.shortest_path(0, 3).expect("0 -> 3");
    assert_eq!(p.vertices, vec![0, 1, 2, 3]);
    assert_eq!(p.distance, 30.0);
    let p = g.shortest_path(3, 0).expect("3 -> 0");
    assert_eq!(p.vertices, vec![3, 2, 1, 0]);
    assert_eq!(g.shortest_path_distance(0, 0), Some(0.0));
    assert_eq!(g.shortest_path(0, 0).unwrap().vertices, vec![0]);
    assert!(g.shortest_path(0, 4).is_none());

    // nearest_vertex picks the closest vertex on the requested level.
    assert_eq!(g.nearest_vertex([21.0, 0.0, 0.0], 0), Some(2));
    assert_eq!(g.nearest_vertex([16.0, 0.0, 0.0], 0), Some(2));
    assert_eq!(g.nearest_vertex([14.0, 0.0, 0.0], 0), Some(1));
    assert_eq!(g.nearest_vertex([0.0, 0.0, 0.0], 7), None);

    // level_bounds_center.
    assert_eq!(g.level_bounds_center(0), Some([15.0, 0.0, 0.0]));
    assert_eq!(g.level_bounds_center(9), Some([15.0, 0.0, 0.0]));

    // from_edges validation.
    assert!(GameGraph::from_edges(0, "bad", &[[0.0; 3]], &[(0, 5, 1.0)]).is_err());
    assert!(GameGraph::from_edges(0, "bad", &[[0.0; 3]], &[(0, 0, f32::NAN)]).is_err());
    assert!(GameGraph::from_edges(0, "bad", &[[0.0; 3]], &[(0, 0, -1.0)]).is_err());

    // Directed graph: unreachable reverse direction.
    let directed = GameGraph::from_edges(
        0,
        "directed",
        &[[0.0; 3], [5.0, 0.0, 0.0], [50.0, 0.0, 0.0]],
        &[(0, 1, 5.0), (1, 0, 5.0), (2, 2, 0.0)],
    )
    .unwrap();
    assert_eq!(directed.shortest_path(0, 1).unwrap().distance, 5.0);
    assert!(directed.shortest_path(0, 2).is_none());
    assert!(directed.shortest_path(2, 0).is_none());
    assert_eq!(directed.shortest_path_distance(2, 2), Some(0.0));

    // from_level_points builds a connected graph over the points.
    let square = [[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [10.0, 10.0, 0.0], [0.0, 10.0, 0.0]];
    let knn = GameGraph::from_level_points(&square, 2).unwrap();
    assert_eq!(knn.vertex_count(), 4);
    assert!(knn.edge_count() >= 4);
    for v in 0..4u32 {
        assert!(!knn.neighbors(v).is_empty(), "vertex {v} has no edges");
    }
    assert!(knn.shortest_path(0, 2).is_some());
}

#[test]
fn moves_occupies_dwells_and_releases() {
    let graph = line_graph();
    let config = AlifeConfig {
        dwell_time: 2.0,
        idle_retry_time: 1.0,
        default_speed: 10.0,
        online_radius: 0.0,
        path_capacity: 0,
    };
    let mut world = AlifeWorld::new(graph, config);
    let t0 = world.add_terrain(terrain("t0", 2, 5, [20.0, 0.0, 0.0]));
    let t1 = world.add_terrain(terrain("t1", 3, 5, [30.0, 0.0, 0.0]));
    let a = world.add_squad(squad("stalker", 4, 0, 10.0));
    let b = world.add_squad(squad("bandit", 4, 0, 10.0));
    assert_eq!((t0, t1, a, b), (0, 1, 0, 1));
    assert_eq!(world.total_agents(), 8);
    assert_eq!(world.squad(a).unwrap().members, vec![0, 1, 2, 3]);
    assert_eq!(world.squad(b).unwrap().members, vec![4, 5, 6, 7]);

    // Tick 1: both idle squads pick a free terrain. A takes the nearest t0
    // (distance 20), B gets t1 (t0 now has only 1 free slot for 4 members).
    world.tick(1.0);
    assert_eq!(world.squad(a).unwrap().state, SquadState::Moving);
    assert_eq!(world.squad(a).unwrap().target, Some(t0));
    assert_eq!(world.squad(a).unwrap().path, vec![0, 1, 2]);
    assert_eq!(world.squad(b).unwrap().state, SquadState::Moving);
    assert_eq!(world.squad(b).unwrap().target, Some(t1));
    assert_eq!(world.squad(b).unwrap().path, vec![0, 1, 2, 3]);
    assert_eq!(world.terrain(t0).unwrap().reserved, 4);
    assert_eq!(world.terrain(t0).unwrap().free_capacity(), 1);
    assert_eq!(world.terrain(t1).unwrap().reserved, 4);
    assert_eq!(world.stats().movements_started, 2);
    assert_eq!(world.stats().movements_started, 2);
    assert_eq!(world.stats().squads_moving, 2);

    // Tick 2: both advance 10 m to vertex 1 (halfway along edge 0->1, in
    // the middle of the second tick they are at vertex 1).
    world.tick(1.0);
    assert_eq!(world.squad(a).unwrap().state, SquadState::Moving);
    assert_eq!(world.squad(a).unwrap().vertex, 1);
    assert_eq!(world.squad(a).unwrap().path_index, 1);
    assert_eq!(world.squad(a).unwrap().position, [10.0, 0.0, 0.0]);
    assert_eq!(world.squad(b).unwrap().vertex, 1);
    assert_eq!(world.stats().occupations, 0);

    // Tick 3: A reaches vertex 2 (t0) and occupies; B reaches vertex 2 too
    // but its destination is vertex 3.
    world.tick(1.0);
    let sa = world.squad(a).unwrap().clone();
    assert_eq!(sa.state, SquadState::Occupying);
    assert_eq!(sa.terrain, Some(t0));
    assert_eq!(sa.target, None);
    assert_eq!(sa.position, [20.0, 0.0, 0.0]);
    assert!(sa.path.is_empty());
    let t0_state = world.terrain(t0).unwrap();
    assert_eq!(t0_state.occupants, 4);
    assert_eq!(t0_state.reserved, 0);
    assert_eq!(t0_state.squads, vec![a]);
    assert_eq!(world.squad(b).unwrap().state, SquadState::Moving);
    assert_eq!(world.squad(b).unwrap().vertex, 2);
    assert_eq!(world.stats().occupations, 1);

    // Tick 4: B arrives at t1; A's dwell timer drops 2.0 -> 1.0.
    world.tick(1.0);
    let sb = world.squad(b).unwrap().clone();
    assert_eq!(sb.state, SquadState::Occupying);
    assert_eq!(sb.terrain, Some(t1));
    assert_eq!(sb.vertex, 3);
    assert_eq!(world.terrain(t1).unwrap().occupants, 4);
    assert_eq!(world.stats().occupations, 2);
    assert_eq!(world.stats().squads_occupying, 2);
    assert_eq!(world.stats().squads_moving, 0);
    assert!((world.squad(a).unwrap().dwell_remaining - 1.0).abs() < 1e-6);

    // Tick 5: A's dwell expires -> leaves t0 and becomes idle.
    world.tick(1.0);
    let sa = world.squad(a).unwrap().clone();
    assert_eq!(sa.state, SquadState::Idle);
    assert_eq!(sa.terrain, None);
    assert_eq!(world.terrain(t0).unwrap().occupants, 0);
    assert!(world.terrain(t0).unwrap().squads.is_empty());
    assert_eq!(world.stats().departures, 1);
    // B is idle? No: B arrived at tick 4 with dwell 2.0, now 1.0 left.
    assert_eq!(world.squad(b).unwrap().state, SquadState::Occupying);

    // Tick 6: A is idle with dwell 0 -> picks a target again (t0 is free
    // and nearest, distance 20 from vertex 2 is 0? A is at vertex 2 = t0;
    // selection picks a terrain and builds the trivial path [2]).
    world.tick(1.0);
    let sa = world.squad(a).unwrap().clone();
    assert_eq!(sa.state, SquadState::Moving);
    assert_eq!(sa.target, Some(t0));
    assert_eq!(sa.path, vec![2]);
    // B's dwell expires in the same tick.
    assert_eq!(world.squad(b).unwrap().state, SquadState::Idle);
    assert_eq!(world.terrain(t1).unwrap().occupants, 0);

    // Tick 7: A arrives immediately (path of one vertex), B is idle and
    // picks t0? t0 now has 4 occupants (A), capacity 5 -> only 1 free, so
    // B picks t1 (its own vertex 3, distance 0).
    world.tick(1.0);
    assert_eq!(world.squad(a).unwrap().state, SquadState::Occupying);
    let sb = world.squad(b).unwrap().clone();
    assert_eq!(sb.state, SquadState::Moving);
    assert_eq!(sb.target, Some(t1));
    assert_eq!(sb.path, vec![3]);
    // Tick 8: B arrives.
    world.tick(1.0);
    assert_eq!(world.squad(b).unwrap().state, SquadState::Occupying);
    for t in world.terrains() {
        assert!(t.occupants + t.reserved <= t.capacity);
        assert!(t.occupants <= t.capacity);
    }
}

#[test]
fn capacity_blocks_and_retries() {
    // Single terrain with capacity 4; two squads of 3 agents: only one fits.
    let graph = line_graph();
    let config = AlifeConfig {
        dwell_time: 1.0,
        idle_retry_time: 2.0,
        default_speed: 10.0,
        online_radius: 0.0,
        path_capacity: 0,
    };
    let mut world = AlifeWorld::new(graph, config);
    let t0 = world.add_terrain(terrain("t0", 1, 4, [10.0, 0.0, 0.0]));
    let a = world.add_squad(squad("stalker", 3, 0, 10.0));
    let b = world.add_squad(squad("bandit", 3, 0, 10.0));
    assert_eq!((t0, a, b), (0, 0, 1));

    world.tick(1.0);
    // A reserved the terrain, B found no capacity.
    assert_eq!(world.squad(a).unwrap().state, SquadState::Moving);
    assert_eq!(world.squad(b).unwrap().state, SquadState::Idle);
    assert_eq!(world.stats().target_failures, 1);
    assert_eq!(world.terrain(t0).unwrap().reserved, 3);
    assert_eq!(world.terrain(t0).unwrap().free_capacity(), 1);

    // Tick 2: A arrives (edge 0->1 is 10 m). B retries only after the
    // 2 s idle retry delay: dwell_remaining was set to 2.0 on tick 1 and
    // decremented by 1 on tick 2 -> still 1.0, no search.
    world.tick(1.0);
    assert_eq!(world.squad(a).unwrap().state, SquadState::Occupying);
    assert_eq!(world.terrain(t0).unwrap().occupants, 3);
    let searches_after_tick2 = world.stats().target_searches;
    assert_eq!(searches_after_tick2, 2); // one search per squad on tick 1
    assert_eq!(world.squad(b).unwrap().state, SquadState::Idle);
    assert_eq!(world.squad(b).unwrap().dwell_remaining, 1.0);

    // Tick 3: A's dwell expires (A is processed first, in id order) and it
    // leaves t0; B's retry timer reaches 0 in the same tick and finds the
    // terrain free again, so B starts moving.
    world.tick(1.0);
    assert_eq!(world.squad(a).unwrap().state, SquadState::Idle);
    assert_eq!(world.terrain(t0).unwrap().occupants, 0);
    let sb = world.squad(b).unwrap().clone();
    assert_eq!(sb.state, SquadState::Moving);
    assert_eq!(sb.target, Some(t0));
    assert_eq!(world.stats().target_searches, 3);
    assert_eq!(world.stats().departures, 1);
    assert_eq!(world.stats().movements_started, 2);
    assert_eq!(world.terrain(t0).unwrap().reserved, 3);

    // Tick 4: B arrives and occupies the terrain.
    world.tick(1.0);
    assert_eq!(world.squad(b).unwrap().state, SquadState::Occupying);
    assert_eq!(world.terrain(t0).unwrap().occupants, 3);
    assert_eq!(world.terrain(t0).unwrap().squads, vec![b]);
}

#[test]
fn unreachable_terrain_is_skipped() {
    // Vertex 0 can reach vertex 1 only; vertex 2 is isolated.
    let graph = GameGraph::from_edges(
        0,
        "sparse",
        &[[0.0; 3], [10.0, 0.0, 0.0], [500.0, 0.0, 0.0]],
        &[(0, 1, 10.0), (1, 0, 10.0)],
    )
    .unwrap();
    let mut world = AlifeWorld::new(graph, AlifeConfig::default());
    // Terrain id 0 is on the unreachable vertex, id 1 is reachable.
    world.add_terrain(terrain("unreachable", 2, 10, [500.0, 0.0, 0.0]));
    world.add_terrain(terrain("reachable", 1, 10, [10.0, 0.0, 0.0]));
    world.add_squad(squad("stalker", 4, 0, 10.0));
    world.tick(1.0);
    let s = world.squad(0).unwrap();
    assert_eq!(s.state, SquadState::Moving);
    assert_eq!(s.target, Some(1), "the unreachable terrain must not be chosen");
    assert_eq!(s.path, vec![0, 1]);
    assert_eq!(world.stats().target_failures, 0);
}

#[test]
fn online_bubble_switches() {
    let graph = line_graph();
    let mut world = AlifeWorld::new(
        graph,
        AlifeConfig {
            dwell_time: 100.0,
            idle_retry_time: 1.0,
            default_speed: 10.0,
            online_radius: 12.0,
            path_capacity: 0,
        },
    );
    world.add_terrain(terrain("far", 3, 10, [30.0, 0.0, 0.0]));
    world.add_squad(squad("stalker", 5, 0, 10.0));
    let center = [0.0, 0.0, 0.0];
    world.set_online_center(center);
    assert_eq!(world.set_online_radius(12.0), ());
    assert!(!world.squad(0).unwrap().online);

    // Explicit update: squad at vertex 0 is within 12 m.
    assert_eq!(world.update_online(center), 1);
    assert!(world.squad(0).unwrap().online);
    assert_eq!(world.online_entities(center), vec![0]);
    assert_eq!(world.stats().online_switches, 1);

    // Tick 1: target selected (does not move yet), still at vertex 0.
    world.tick(1.0);
    assert!(world.squad(0).unwrap().online);
    assert_eq!(world.stats().agents_online, 5);
    assert_eq!(world.stats().agents_offline, 0);

    // Tick 2: moves 10 m to vertex 1 -> distance 10 <= 12, still online.
    world.tick(1.0);
    assert_eq!(world.squad(0).unwrap().vertex, 1);
    assert!(world.squad(0).unwrap().online);
    assert_eq!(world.online_entities(center), vec![0]);

    // Tick 3: moves 10 m to vertex 2 -> distance 20 > 12 -> offline.
    world.tick(1.0);
    assert_eq!(world.squad(0).unwrap().vertex, 2);
    assert!(!world.squad(0).unwrap().online);
    assert!(world.online_entities(center).is_empty());
    assert_eq!(world.stats().squads_online, 0);
    assert_eq!(world.stats().squads_offline, 1);
    assert_eq!(world.stats().agents_online, 0);
    assert_eq!(world.stats().agents_offline, 5);
    assert_eq!(world.stats().online_switches, 2); // explicit update (off -> on) + tick 3 (on -> off)

    // Disabling the radius switches everyone offline.
    world.set_online_radius(0.0);
    world.tick(1.0);
    assert_eq!(world.update_online(center), 0);
    assert!(!world.squad(0).unwrap().online);
}

#[test]
fn input_sanitising() {
    let graph = line_graph();
    let mut world = AlifeWorld::new(graph, AlifeConfig::default());
    world.add_terrain(terrain("t", 1, 4, [10.0, 0.0, 0.0]));
    world.add_squad(squad("stalker", 2, 0, 4.0));
    // Zero, negative and NaN dt must not move or panic.
    for dt in [0.0, -1.0, f32::NAN] {
        world.tick(dt);
    }
    let s = world.squad(0).unwrap();
    assert_eq!(s.position, [0.0, 0.0, 0.0]);
    assert_eq!(world.stats().ticks, 3);
    assert_eq!(world.stats().movements_started, 1);
}

#[test]
fn deterministic_same_seed_same_world() {
    fn build() -> AlifeWorld {
        // 6-node ring-ish graph with shortcuts.
        let positions = [
            [0.0, 0.0, 0.0],
            [15.0, 0.0, 0.0],
            [30.0, 5.0, 0.0],
            [40.0, 20.0, 0.0],
            [20.0, 30.0, 0.0],
            [-5.0, 20.0, 0.0],
        ];
        let edges = [
            (0, 1, 15.0),
            (1, 0, 15.0),
            (1, 2, 15.8),
            (2, 1, 15.8),
            (2, 3, 18.0),
            (3, 2, 18.0),
            (3, 4, 22.4),
            (4, 3, 22.4),
            (4, 5, 26.9),
            (5, 4, 26.9),
            (5, 0, 20.6),
            (0, 5, 20.6),
            (0, 2, 30.4),
            (2, 0, 30.4),
            (1, 4, 30.4),
            (4, 1, 30.4),
        ];
        let graph = GameGraph::from_edges(
            0,
            "ring",
            &positions,
            &edges.iter().map(|&(a, b, d)| (a, b, d)).collect::<Vec<_>>(),
        )
        .unwrap();
        let config = AlifeConfig {
            dwell_time: 3.0,
            idle_retry_time: 1.0,
            default_speed: 6.0,
            online_radius: 20.0,
            path_capacity: 0,
        };
        let mut world = AlifeWorld::new(graph, config);
        for (i, &v) in [0u32, 2, 4, 5, 1, 3].iter().enumerate() {
            world.add_terrain(TerrainSpec {
                name: format!("t{i}"),
                position: positions[v as usize],
                vertex: v,
                capacity: if i % 2 == 0 { 6 } else { 3 },
                synthetic: false,
            });
        }
        for i in 0..12usize {
            world.add_squad(SquadSpec {
                faction: ["stalker", "bandit", "dolg"][i % 3].to_string(),
                member_count: 2 + (i as u32 % 4),
                start_vertex: (i * 5 % 6) as u32,
                speed: 4.0 + (i % 3) as f32 * 0.75,
            });
        }
        world.set_online_center([15.0, 10.0, 0.0]);
        world
    }

    fn run(mut world: AlifeWorld, ticks: usize) -> AlifeWorld {
        for _ in 0..ticks {
            world.tick(0.5);
        }
        world
    }

    let a = run(build(), 240);
    let b = run(build(), 240);

    assert_eq!(a.stats(), b.stats());
    assert_eq!(a.total_agents(), b.total_agents());
    assert_eq!(a.squads().len(), b.squads().len());
    for (sa, sb) in a.squads().iter().zip(b.squads().iter()) {
        assert_eq!(sa.id, sb.id);
        assert_eq!(sa.faction, sb.faction);
        assert_eq!(sa.members, sb.members);
        assert_eq!(sa.state, sb.state);
        assert_eq!(sa.terrain, sb.terrain);
        assert_eq!(sa.target, sb.target);
        assert_eq!(sa.path, sb.path);
        assert_eq!(sa.path_index, sb.path_index);
        assert_eq!(sa.edge_progress.to_bits(), sb.edge_progress.to_bits());
        assert_eq!(sa.position.map(f32::to_bits), sb.position.map(f32::to_bits));
        assert_eq!(sa.vertex, sb.vertex);
        assert_eq!(sa.online, sb.online);
        assert_eq!(sa.dwell_remaining.to_bits(), sb.dwell_remaining.to_bits());
    }
    for (ta, tb) in a.terrains().iter().zip(b.terrains().iter()) {
        assert_eq!(ta.id, tb.id);
        assert_eq!(ta.occupants, tb.occupants);
        assert_eq!(ta.reserved, tb.reserved);
        assert_eq!(ta.squads, tb.squads);
    }
    // The run actually exercised the state machine.
    let s = a.stats();
    assert!(s.ticks == 240);
    assert!(s.movements_started > 12, "movements: {}", s.movements_started);
    assert!(s.occupations > 12, "occupations: {}", s.occupations);
    assert!(s.departures > 0, "departures: {}", s.departures);
    assert!(s.online_switches > 0, "online switches: {}", s.online_switches);
    assert!(s.squads_online > 0 && s.squads_offline > 0);
    for t in a.terrains() {
        assert!(t.occupants + t.reserved <= t.capacity, "over capacity");
        assert!(t.occupants <= t.capacity);
    }
    // Counters consistency: every arrival matches an occupation, every
    // occupation of a moving squad has a movement started.
    assert!(s.occupations <= s.movements_started);
    assert!(s.departures <= s.occupations);
    // The gauges add up.
    assert_eq!(s.squads_idle + s.squads_moving + s.squads_occupying, a.squads().len() as u32);
    assert_eq!(s.squads_online + s.squads_offline, a.squads().len() as u32);
    assert_eq!(s.agents_online + s.agents_offline, a.total_agents());
}

#[test]
#[should_panic(expected = "start vertex")]
fn add_squad_panics_on_bad_vertex() {
    let graph = line_graph();
    let mut world = AlifeWorld::new(graph, AlifeConfig::default());
    world.add_squad(squad("stalker", 1, 99, 1.0));
}

#[test]
#[should_panic(expected = "member_count")]
fn add_squad_panics_on_zero_members() {
    let graph = line_graph();
    let mut world = AlifeWorld::new(graph, AlifeConfig::default());
    world.add_squad(squad("stalker", 0, 0, 1.0));
}

#[test]
fn export_import_state_roundtrip_and_continuation() {
    let config = AlifeConfig {
        dwell_time: 2.0,
        idle_retry_time: 1.0,
        default_speed: 10.0,
        online_radius: 25.0,
        path_capacity: 0,
    };
    let build = |cfg: AlifeConfig| {
        let mut w = AlifeWorld::new(line_graph(), cfg);
        w.add_terrain(terrain("t0", 2, 5, [20.0, 0.0, 0.0]));
        w.add_terrain(terrain("t1", 3, 5, [30.0, 0.0, 0.0]));
        w.add_squad(squad("stalker", 4, 0, 10.0));
        w.add_squad(squad("bandit", 4, 0, 7.5));
        w.set_online_center([10.0, 0.0, 0.0]);
        w
    };
    let mut a = build(config.clone());
    for _ in 0..17 {
        a.tick(0.5);
    }
    let state = a.export_state();
    assert_eq!(state, a.export_state(), "export is pure");
    assert_eq!(state.stats.ticks, 17);
    assert!(state.stats.movements_started > 0);

    let mut b = build(config.clone());
    b.tick(1.0);
    b.import_state(&state).expect("valid state imports");
    assert_eq!(b.export_state(), state, "roundtrip is exact");
    assert_eq!(b.stats(), a.stats());

    // Continuation: both worlds advance identically after the restore.
    for _ in 0..80 {
        a.tick(0.5);
        b.tick(0.5);
    }
    assert_eq!(a.stats(), b.stats());
    assert_eq!(a.squads().len(), b.squads().len());
    for (sa, sb) in a.squads().iter().zip(b.squads().iter()) {
        assert_eq!(sa.id, sb.id);
        assert_eq!(sa.state, sb.state);
        assert_eq!(sa.terrain, sb.terrain);
        assert_eq!(sa.target, sb.target);
        assert_eq!(sa.path, sb.path);
        assert_eq!(sa.path_index, sb.path_index);
        assert_eq!(sa.edge_progress.to_bits(), sb.edge_progress.to_bits());
        assert_eq!(sa.position.map(f32::to_bits), sb.position.map(f32::to_bits));
        assert_eq!(sa.vertex, sb.vertex);
        assert_eq!(sa.online, sb.online);
        assert_eq!(sa.dwell_remaining.to_bits(), sb.dwell_remaining.to_bits());
    }
    for (ta, tb) in a.terrains().iter().zip(b.terrains().iter()) {
        assert_eq!(ta.occupants, tb.occupants);
        assert_eq!(ta.reserved, tb.reserved);
        assert_eq!(ta.squads, tb.squads);
    }

    // Invalid states are rejected and leave the world untouched.
    let before = b.export_state();
    let mut bad = before.clone();
    bad.squads[0].vertex = 999;
    assert!(b.import_state(&bad).is_err());
    assert_eq!(b.export_state(), before);
    let mut bad = before.clone();
    bad.terrains[0].squads.push(77);
    assert!(b.import_state(&bad).is_err());
    assert_eq!(b.export_state(), before);
    let mut bad = before.clone();
    bad.total_agents += 1;
    assert!(b.import_state(&bad).is_err());
    assert_eq!(b.export_state(), before);
    let mut bad = before.clone();
    bad.online_center = Some([f32::NAN, 0.0, 0.0]);
    assert!(b.import_state(&bad).is_err());
    assert_eq!(b.export_state(), before);
}
