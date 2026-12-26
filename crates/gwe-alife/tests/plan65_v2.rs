//! Plan 65 V2: the shared `AlifeWorldState::validate` (used by
//! `AlifeWorld::import_state` and the snapshot loader) rejects broken route
//! edges, a wrong final route vertex, single-vertex routes that are not the
//! target terrain vertex/current vertex, and dense member-id gaps; legal
//! single-vertex stays and valid routes import exactly.

use gwe_alife::{
    AlifeConfig, AlifeWorld, GameGraph, SquadState, TerrainSpec, MAX_ALIFE_AGENTS,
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

fn config() -> AlifeConfig {
    AlifeConfig {
        dwell_time: 20.0,
        idle_retry_time: 2.0,
        default_speed: 4.0,
        online_radius: 0.0,
        path_capacity: 0,
    }
}

fn world_with_moving_squad() -> AlifeWorld {
    let mut world = AlifeWorld::new(line_graph(), config());
    world.add_terrain(TerrainSpec {
        name: "target".to_owned(),
        position: [30.0, 0.0, 0.0],
        vertex: 3,
        capacity: 10,
        synthetic: false,
    });
    world.add_squad(gwe_alife::SquadSpec {
        faction: "stalker".to_owned(),
        member_count: 2,
        start_vertex: 0,
        speed: 4.0,
    });
    // Idle dwell starts at zero: one tiny tick selects the target terrain and
    // fills the route [0, 1, 2, 3] without advancing along it yet.
    world.tick(0.001);
    let state = world.export_state();
    let squad = &state.squads[0];
    assert_eq!(squad.state, SquadState::Moving);
    assert_eq!(squad.path, vec![0, 1, 2, 3]);
    assert_eq!(squad.target, Some(0));
    world
}

#[test]
fn shared_validator_accepts_valid_route_and_rejects_broken_variants() {
    let source = world_with_moving_squad();
    let valid = source.export_state();
    let mut target = world_with_moving_squad();
    target.import_state(&valid).expect("valid state imports");
    assert_eq!(target.export_state(), valid);

    let before = target.export_state();
    let reject = |target: &mut AlifeWorld, bad: &gwe_alife::AlifeWorldState, what: &str, needle: &str| {
        let err = target
            .import_state(bad)
            .expect_err(&format!("{what} must be rejected"));
        let text = format!("{err}");
        assert!(text.contains(needle), "{what}: unexpected error: {text}");
        assert_eq!(target.export_state(), before, "{what}: failed import must not mutate");
    };

    // 1) Broken route edge after the current edge: the current edge (0 -> 1)
    // stays valid, only the later pair 1 -> 1 does not exist.
    let mut bad = valid.clone();
    bad.squads[0].path[2] = 1;
    reject(&mut target, &bad, "late broken route edge", "route edge");

    // 2) Last route vertex is not the target terrain vertex (3).
    let mut bad = valid.clone();
    let last = bad.squads[0].path.len() - 1;
    bad.squads[0].path[last] = 2;
    reject(
        &mut target,
        &bad,
        "wrong final route vertex",
        "target terrain vertex",
    );

    // 3) Single-vertex route that is not the target terrain vertex while it
    // still matches the current vertex.
    let mut bad = valid.clone();
    bad.squads[0].path = vec![2];
    bad.squads[0].path_index = 0;
    bad.squads[0].edge_progress = 0.0;
    bad.squads[0].vertex = 2;
    reject(
        &mut target,
        &bad,
        "single-vertex route away from the target vertex",
        "single-vertex route",
    );

    // 4) Dense member id gap: id outside the 0..total_agents range.
    let mut bad = valid.clone();
    bad.squads[0].members[1] = bad.total_agents;
    assert!(bad.total_agents <= MAX_ALIFE_AGENTS);
    reject(
        &mut target,
        &bad,
        "member id gap",
        "dense member range",
    );

    // 5) Duplicate member id.
    let mut bad = valid.clone();
    let dup = bad.squads[0].members[0];
    bad.squads[0].members[1] = dup;
    reject(&mut target, &bad, "duplicate member id", "listed more than once");
}

#[test]
fn shared_validator_accepts_legal_single_vertex_stay() {
    let source = world_with_moving_squad();
    let mut legal_stay = source.export_state();
    // Legal single-vertex route: standing on the target terrain vertex.
    legal_stay.squads[0].path = vec![3];
    legal_stay.squads[0].path_index = 0;
    legal_stay.squads[0].edge_progress = 0.0;
    legal_stay.squads[0].vertex = 3;
    assert_eq!(legal_stay.terrains[0].vertex, 3);

    let mut target = world_with_moving_squad();
    target
        .import_state(&legal_stay)
        .expect("legal single-vertex stay imports");
    assert_eq!(target.export_state(), legal_stay);
    // The next tick arrives and occupies the terrain at the same vertex.
    target.tick(0.1);
    let after = target.export_state();
    assert_eq!(after.squads[0].state, SquadState::Occupying);
    assert_eq!(after.squads[0].terrain, Some(0));
    assert_eq!(after.terrains[0].occupants, 2);
    assert_eq!(after.terrains[0].reserved, 0);
}
