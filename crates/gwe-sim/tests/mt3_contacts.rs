//! Plan 62 MT3.0. Sequential fixtures for pair search and component solving.
//! Keep these independent of the solver's private grid, rank and scratch.
//! Mixed long/ordinary identity order belongs to the separate 79/C1 fix.

use gwe_physics::{BodyDesc, CharacterId, ColliderShape, PhysicsWorld, Vec3};
use gwe_physics_rapier::RapierPhysicsWorld;
use gwe_sim::agent_contacts::{
    capsule_distance, AgentContacts, ContactAgent, ContactReport, ContactScratchStats,
    MAX_CORRECTION_M, MIN_SEPARATION, RESIDUAL_EPS,
};

fn scene() -> RapierPhysicsWorld {
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(60.0, 0.5, 60.0))
                .at(Vec3::new(0.0, -0.5, 0.0)),
        )
        .unwrap();
    world.step(1.0 / 60.0);
    world
}

fn input(slot: usize, z: f32, from: f32, to: f32) -> ContactAgent {
    ContactAgent {
        agent: slot,
        id: 700 + slot as u32 * 3,
        generation: 1 + (slot % 3) as u32,
        character: CharacterId(slot as u32),
        old: Vec3::new(from, 0.92, z),
        proposed: Vec3::new(to, 0.92, z),
    }
}

type Output = Vec<((u32, u32), [u32; 3])>;

fn solve(
    world: &RapierPhysicsWorld,
    agents: &[ContactAgent],
) -> (Output, ContactReport, ContactScratchStats) {
    let mut solver = AgentContacts::new();
    let mut end: Vec<_> = agents.iter().map(|a| a.proposed).collect();
    let report = solver.resolve(world, agents, &mut end);
    assert_eq!((report.invalid_inputs, report.budget_rejected), (0, 0));
    let stats = solver.scratch_stats();
    let mut output: Output = agents
        .iter()
        .zip(&end)
        .map(|(a, p)| {
            assert!(p.is_finite());
            (
                (a.id, a.generation),
                [p.x.to_bits(), p.y.to_bits(), p.z.to_bits()],
            )
        })
        .collect();
    output.sort_unstable_by_key(|row| row.0);
    assert!(output.windows(2).all(|p| p[0].0 != p[1].0));
    check_small_pairs(agents, &end, report, &stats);
    (output, report, stats)
}

// Exhaustive check for short, horizontal sweeps along X. Intersect the two
// ranges directly without enumerating any bucket. The 1.5 m grid pitch and
// 0.1 mm extra allowance pin the current sequential baseline. Report both
// candidate and watched counts: grid neighbors alone cannot define islands.
fn check_small_pairs(
    agents: &[ContactAgent],
    end: &[Vec3],
    report: ContactReport,
    stats: &ContactScratchStats,
) {
    let n = agents.len();
    let reach = MIN_SEPARATION * 0.5 + MAX_CORRECTION_M;
    let cells = |x: f32, y: f32| {
        (
            ((x.min(y) - reach) / 1.5).floor(),
            ((x.max(y) + reach) / 1.5).floor(),
        )
    };
    let overlaps = |(a, b): (f32, f32), (c, d): (f32, f32)| a <= d && c <= b;
    let mut candidates = 0;
    let mut colliding = 0;
    let mut residual = 0;
    let mut allowance = vec![0.0_f32; n];
    let mut pairs = Vec::new();
    for (i, a) in agents.iter().enumerate() {
        assert_eq!((a.old.y, a.old.z), (a.proposed.y, a.proposed.z));
        for (j, b) in agents.iter().enumerate().skip(i + 1) {
            if overlaps(cells(a.old.x, a.proposed.x), cells(b.old.x, b.proposed.x))
                && overlaps(cells(a.old.z, a.old.z), cells(b.old.z, b.old.z))
            {
                candidates += 1;
            }
            // The interval of relative X either contains zero or has its
            // closest point at one endpoint. Y and Z are constant.
            let start = capsule_distance(a.old, b.old);
            let stop = capsule_distance(a.proposed, b.proposed);
            let crosses = (a.old.x - b.old.x) * (a.proposed.x - b.proposed.x) <= 0.0;
            let closest = if crosses {
                capsule_distance(Vec3::new(b.old.x, a.old.y, a.old.z), b.old)
            } else {
                start.min(stop)
            };
            colliding += u64::from(closest < MIN_SEPARATION);
            residual += u64::from(MIN_SEPARATION - capsule_distance(end[i], end[j]) > RESIDUAL_EPS);
            for k in [i, j] {
                allowance[k] = allowance[k].max(MIN_SEPARATION - start);
            }
            pairs.push((i, j, closest, stop));
        }
    }
    assert_eq!(
        (report.candidates, report.colliding, report.residual_pairs),
        (candidates, colliding, residual)
    );
    let budget = |i: usize| {
        ((agents[i].old - agents[i].proposed).length() + allowance[i] + 1e-4).min(MAX_CORRECTION_M)
    };
    let mut graph = vec![Vec::new(); n];
    for (i, j, closest, stop) in pairs {
        if closest < MIN_SEPARATION + MAX_CORRECTION_M
            || stop < MIN_SEPARATION + budget(i) + budget(j)
        {
            graph[i].push(j);
            graph[j].push(i);
        }
    }
    let mut degrees = vec![0; graph.iter().map(Vec::len).max().unwrap_or(0) + 1];
    let mut seen = vec![false; n];
    let mut components = Vec::new();
    for root in 0..n {
        degrees[graph[root].len()] += 1;
        if seen[root] {
            continue;
        }
        let mut stack = vec![root];
        let (mut nodes, mut twice_edges) = (0, 0);
        while let Some(i) = stack.pop() {
            if std::mem::replace(&mut seen[i], true) {
                continue;
            }
            nodes += 1;
            twice_edges += graph[i].len();
            stack.extend(graph[i].iter().copied());
        }
        components.push((nodes, twice_edges / 2));
    }
    components.sort_unstable();
    assert_eq!(stats.neighbor_histogram, degrees);
    assert_eq!(stats.max_component, components.last().unwrap().0);
    assert_eq!(
        stats.watch_len,
        components.iter().map(|c| c.1).sum::<usize>()
    );
    println!("MT3 candidates={candidates} watch={} components(nodes,edges)={components:?} corrections={} wall_checks={} residual={residual}",
             stats.watch_len, report.corrections, report.wall_checks);
}

#[test]
fn disconnected_components_match_isolated_solves_and_permutations() {
    let world = scene();
    let mut agents = vec![
        // D3: two stationary neighbors can squeeze a previously clear inner pair.
        input(0, -12.0, -0.20, -0.20),
        input(1, -12.0, 0.0, -0.01),
        input(2, -12.0, 1.50, 1.51),
        input(3, -12.0, 1.70, 1.70),
        // A separate crossing.
        input(4, 0.0, -0.50, 0.10),
        input(5, 0.0, 0.50, -0.10),
        // Beyond the ground slab: reject the correction on missing support.
        input(6, 70.0, -0.44, -0.20),
        input(7, 70.0, 0.44, 0.20),
    ];
    let (expected, baseline, stats) = solve(&world, &agents);
    assert_eq!(stats.max_component, 4);
    assert_eq!((baseline.candidates, stats.watch_len), (8, 7));
    assert_eq!((baseline.corrections, baseline.residual_pairs), (4, 2));
    assert_eq!(baseline.crossing, 1);
    assert!(baseline.ground_rejected > 0);
    let mut isolated = Vec::new();
    for group in [&agents[..4], &agents[4..6], &agents[6..]] {
        isolated.extend(solve(&world, group).0);
    }
    assert_eq!(
        expected, isolated,
        "island split changed a committed position"
    );
    for shift in 0..agents.len() {
        agents.rotate_left(1);
        agents.reverse();
        let (output, report, _) = solve(&world, &agents);
        assert_eq!(expected, output, "permutation {shift}");
        assert_eq!(report, baseline);
        agents.reverse();
    }
}

#[test]
fn one_dense_chain_stays_one_component_even_with_stationary_neighbors() {
    let world = scene();
    let mut agents: Vec<_> = (0..64)
        .map(|i| {
            let x = -24.0 + 0.75 * i as f32;
            input(i, -1.5, x, if i % 2 == 0 { x + 0.20 } else { x })
        })
        .collect();
    let (expected, report, stats) = solve(&world, &agents);
    assert_eq!(stats.max_component, agents.len());
    assert_eq!(report.moved, 32);
    assert_eq!(report.colliding, 32);
    assert_eq!((report.corrections, report.residual_pairs), (32, 0));
    agents.reverse();
    let (output, reversed, _) = solve(&world, &agents);
    assert_eq!(output, expected);
    assert_eq!(report, reversed);
}

#[test]
fn two_long_sweeps_are_tested_once_in_either_input_order() {
    let world = scene();
    let mut agents = [
        input(1, 0.0, -4000.0, 4000.0),
        input(2, 0.0, 4000.0, -4000.0),
    ];
    let mut solver = AgentContacts::new();
    for _ in 0..2 {
        let mut positions = agents.map(|a| a.proposed);
        let report = solver.resolve(&world, &agents, &mut positions);
        assert_eq!(
            (report.long_moves, report.candidates, report.colliding),
            (2, 1, 1)
        );
        assert_eq!(report.budget_rejected, 0);
        agents.reverse();
    }
}
