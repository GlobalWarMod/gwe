//! Plan 79/C1: the exact long-move fallback of the contact solver.
//!
//! The spatial grid resolves ordinary (short) pairs; long-move agents are
//! resolved by an exact pass that must cover *every* pair involving a long
//! agent, independent of the identity rank order, with canonical pair
//! arguments, a budget check before any mutation and no duplicate pairs.

use std::collections::BTreeSet;

use gwe_physics::{BodyDesc, CharacterId, ColliderShape, PhysicsWorld, Vec3};
use gwe_physics_rapier::RapierPhysicsWorld;
use gwe_sim::agent_contacts::{
    capsule_distance, swept_min_distance, AgentContacts, ContactAgent, ContactReport,
    MAX_CORRECTION_M, MIN_SEPARATION,
};

/// Flat static floor covering `[-half, half] × [-half, half]` at `y = 0`.
fn flat_world(half: f32) -> RapierPhysicsWorld {
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(half, 0.5, half))
                .at(Vec3::new(0.0, -0.5, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    world.step(1.0 / 60.0);
    world
}

fn agent(i: usize, id: u32, old: Vec3, proposed: Vec3) -> ContactAgent {
    ContactAgent {
        agent: i,
        id,
        generation: 1,
        character: CharacterId(id),
        old,
        proposed,
    }
}

/// Review case: one agent sweeps 4 km through a stationary agent at the
/// origin. The outcome must be identical whichever of the two gets the
/// lower id (the long agent used to skip lower-rank partners).
#[test]
fn c1_id_swap_long_crossing_is_symmetric() {
    let physics = flat_world(6000.0);
    let (start, end) = (Vec3::new(-2000.0, 1.0, 0.0), Vec3::new(2000.0, 1.0, 0.0));
    let standing = Vec3::new(0.0, 1.0, 0.0);
    let run = |moving_id: u32, standing_id: u32| -> (ContactReport, Vec3, Vec3) {
        let agents = [
            agent(0, moving_id, start, end),
            agent(1, standing_id, standing, standing),
        ];
        let mut positions = [end, standing];
        let mut solver = AgentContacts::new();
        let report = solver.resolve(&physics, &agents, &mut positions);
        (report, positions[0], positions[1])
    };
    let (a, a_moving, a_standing) = run(0, 1);
    let (b, b_moving, b_standing) = run(1, 0);

    assert_eq!(a.long_moves, 1);
    assert_eq!(b.long_moves, 1);
    assert_eq!(a.budget_rejected, 0);
    assert_eq!(b.budget_rejected, 0);
    assert_eq!(a.candidates, 1, "the long agent must test the standing one");
    assert_eq!(b.candidates, 1, "lower-rank standing agent still tested");
    assert_eq!(a.crossing, 1, "the pass-through pair is stopped");
    assert_eq!(b.crossing, 1, "the pass-through pair is stopped");
    assert_eq!(a_standing, standing, "stationary side never yields");
    assert_eq!(b_standing, standing, "stationary side never yields");
    assert_eq!(
        (a_moving.x.to_bits(), a_moving.y.to_bits(), a_moving.z.to_bits()),
        (b_moving.x.to_bits(), b_moving.y.to_bits(), b_moving.z.to_bits()),
        "id swap changed the corrected position: {a_moving:?} vs {b_moving:?}"
    );
    assert!(
        a_moving.x < end.x && end.x - a_moving.x <= MAX_CORRECTION_M + 0.01,
        "retreat within the correction budget: {a_moving:?}"
    );
}

/// Grid cell count of one agent's grown swept rectangle (replica of the
/// solver's private `cell_range` / `GRID_REACH` for the reference oracle).
fn swept_cells(old: Vec3, proposed: Vec3) -> (i32, i32, i32, i32) {
    const CELL: f32 = 1.5;
    const REACH: f32 = 0.5 * (2.0 * 0.35 + 0.02) + MAX_CORRECTION_M;
    let x0 = ((old.x.min(proposed.x) - REACH) / CELL).floor() as i32;
    let x1 = ((old.x.max(proposed.x) + REACH) / CELL).floor() as i32;
    let z0 = ((old.z.min(proposed.z) - REACH) / CELL).floor() as i32;
    let z1 = ((old.z.max(proposed.z) + REACH) / CELL).floor() as i32;
    (x0, x1, z0, z1)
}

fn is_long(old: Vec3, proposed: Vec3) -> bool {
    let (x0, x1, z0, z1) = swept_cells(old, proposed);
    let nx = (i64::from(x1) - i64::from(x0) + 1) as u64;
    let nz = (i64::from(z1) - i64::from(z0) + 1) as u64;
    nx * nz > 4096
}

/// Small-N reference: enumerate every unordered valid pair; a pair is a
/// candidate when at least one side is a long agent or the two grown grid
/// rectangles share a cell. Compares the unique candidate count, the
/// colliding count and the residual enumeration of the final positions.
#[test]
fn c1_small_n_matches_pair_oracle_under_permutations() {
    let physics = flat_world(6000.0);
    // Two long agents (big X sweeps, one with the lower id, one in the
    // middle) and three short agents around the crossing points.
    let base = vec![
        agent(0, 0, Vec3::new(-3000.0, 0.9, 0.0), Vec3::new(3000.0, 0.9, 0.0)),
        agent(1, 1, Vec3::new(0.0, 0.9, 1.0), Vec3::new(0.02, 0.9, 1.0)),
        agent(
            2,
            2,
            Vec3::new(0.0, 0.9, -1.0),
            Vec3::new(0.01, 0.9, -1.0),
        ),
        agent(3, 3, Vec3::new(5.0, 0.9, 0.0), Vec3::new(5.02, 0.9, 0.0)),
        agent(4, 4, Vec3::new(-2800.0, 0.9, 0.0), Vec3::new(2800.0, 0.9, 0.0)),
    ];
    // One invalid agent (NaN) must be excluded from every list.
    let mut agents = base.clone();
    agents.push(agent(
        5,
        5,
        Vec3::new(0.0, 0.9, 0.3),
        Vec3::new(f32::NAN, 0.9, 0.3),
    ));

    let valid: Vec<bool> = agents
        .iter()
        .map(|a| a.old.x.is_finite() && a.proposed.x.is_finite())
        .collect();
    let long: Vec<bool> = agents
        .iter()
        .map(|a| valid[a.agent] && is_long(a.old, a.proposed))
        .collect();
    assert_eq!(
        long.iter().filter(|&&l| l).count(),
        2,
        "both 5.6/6 km sweeps are long: {long:?}"
    );
    // Expected unique candidate pairs.
    let mut expected: BTreeSet<(u32, u32)> = BTreeSet::new();
    let mut expected_colliding = 0u64;
    for i in 0..agents.len() {
        for j in i + 1..agents.len() {
            if !valid[i] || !valid[j] {
                continue;
            }
            let candidate = if long[i] || long[j] {
                true
            } else {
                let (ax0, ax1, az0, az1) = swept_cells(agents[i].old, agents[i].proposed);
                let (bx0, bx1, bz0, bz1) = swept_cells(agents[j].old, agents[j].proposed);
                ax0 <= bx1 && bx0 <= ax1 && az0 <= bz1 && bz0 <= az1
            };
            if candidate {
                expected.insert((agents[i].agent as u32, agents[j].agent as u32));
                let da = agents[i].proposed - agents[i].old;
                let db = agents[j].proposed - agents[j].old;
                let (min_dist, _) = swept_min_distance(agents[i].old, da, agents[j].old, db);
                if min_dist < MIN_SEPARATION {
                    expected_colliding += 1;
                }
            }
        }
    }

    let run = |agents: &[ContactAgent]| -> (Vec<(u32, u32, Vec3)>, ContactReport) {
        let mut positions: Vec<Vec3> = agents.iter().map(|a| a.proposed).collect();
        let mut solver = AgentContacts::new();
        let report = solver.resolve(&physics, agents, &mut positions);
        let mut rows: Vec<(u32, u32, Vec3)> = agents
            .iter()
            .zip(&positions)
            .map(|(a, &p)| (a.id, a.generation, p))
            .collect();
        rows.sort_by_key(|&(id, gen, _)| (id, gen));
        (rows, report)
    };

    let (reference_rows, report) = run(&agents);
    assert_eq!(report.invalid_inputs, 1);
    assert_eq!(report.long_moves, 2);
    assert_eq!(report.budget_rejected, 0);
    assert_eq!(
        report.candidates,
        expected.len() as u64,
        "every pair involving a long agent is tested once, no duplicates"
    );
    assert_eq!(
        report.colliding, expected_colliding,
        "the oracle's swept collisions match the solver"
    );

    // Final positions must contain no unreported residual overlap.
    let mut residual_pairs = 0u64;
    for i in 0..reference_rows.len() {
        for j in i + 1..reference_rows.len() {
            if capsule_distance(reference_rows[i].2, reference_rows[j].2)
                < MIN_SEPARATION - 1.0e-3
            {
                residual_pairs += 1;
            }
        }
    }
    assert_eq!(residual_pairs, report.residual_pairs);

    // Any input permutation gives the identical canonical outcome.
    for perm_seed in [1usize, 2, 3] {
        let mut permuted = agents.clone();
        // Deterministic rotation / reversal does not need an RNG.
        if perm_seed == 2 {
            permuted.reverse();
        } else if perm_seed == 1 {
            permuted.rotate_left(2);
        } else {
            permuted.swap(0, 4);
            permuted.swap(2, 5);
        }
        let (rows, other) = run(&permuted);
        assert_eq!(other.candidates, report.candidates, "permutation {perm_seed}");
        assert_eq!(other.colliding, report.colliding, "permutation {perm_seed}");
        assert_eq!(
            rows.iter()
                .map(|r| (r.0, r.1, r.2.x.to_bits(), r.2.y.to_bits(), r.2.z.to_bits()))
                .collect::<Vec<_>>(),
            reference_rows
                .iter()
                .map(|r| (r.0, r.1, r.2.x.to_bits(), r.2.y.to_bits(), r.2.z.to_bits()))
                .collect::<Vec<_>>(),
            "permutation {perm_seed} changed the outcome"
        );
    }
}

/// Same decision under 1 / 4 / 8 worker threads and permuted input order.
#[test]
fn c1_threads_and_order_give_identical_outcomes() {
    let physics = flat_world(6000.0);
    let base = vec![
        agent(0, 7, Vec3::new(-3000.0, 0.9, 0.0), Vec3::new(3000.0, 0.9, 0.0)),
        agent(1, 2, Vec3::new(0.0, 0.9, 1.0), Vec3::new(0.02, 0.9, 1.0)),
        agent(
            2,
            5,
            Vec3::new(0.0, 0.9, -1.0),
            Vec3::new(0.01, 0.9, -1.0),
        ),
        agent(3, 4, Vec3::new(5.0, 0.9, 0.0), Vec3::new(5.02, 0.9, 0.0)),
        agent(4, 1, Vec3::new(-2800.0, 0.9, 0.0), Vec3::new(2800.0, 0.9, 0.0)),
    ];
    let run = |threads: usize, perm: [usize; 5]| -> Vec<(u32, u32, u32, u32, u32)> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        pool.install(|| {
            let agents: Vec<ContactAgent> = perm.iter().map(|&k| base[k]).collect();
            let mut positions: Vec<Vec3> = agents.iter().map(|a| a.proposed).collect();
            let mut solver = AgentContacts::new();
            let report = solver.resolve(&physics, &agents, &mut positions);
            assert_eq!(report.budget_rejected, 0);
            // 2 long × 3 short + 1 long–long + 1 short–short grid pair (1,2).
            assert_eq!(report.candidates, 8, "exact fallback + grid pairs");
            let mut rows: Vec<(u32, u32, Vec3)> = agents
                .iter()
                .zip(&positions)
                .map(|(a, &p)| (a.id, a.generation, p))
                .collect();
            rows.sort_by_key(|&(id, gen, _)| (id, gen));
            rows.iter()
                .map(|&(id, gen, p)| (id, gen, p.x.to_bits(), p.y.to_bits(), p.z.to_bits()))
                .collect()
        })
    };
    let reference = run(1, [0, 1, 2, 3, 4]);
    for (threads, perm) in [
        (4, [0, 1, 2, 3, 4]),
        (4, [4, 3, 2, 1, 0]),
        (8, [2, 0, 4, 1, 3]),
    ] {
        assert_eq!(run(threads, perm), reference, "threads {threads} perm {perm:?}");
    }
}

/// Per-agent cell threshold: 4095 and 4096 cells stay on the grid path,
/// 4097 cells fall back to the exact pass (`long_moves = 1`).
#[test]
fn c1_cell_thresholds_4095_4096_4097() {
    let physics = RapierPhysicsWorld::new();
    let cases = [
        // (old, proposed, expected long, cells)
        (
            Vec3::new(0.0, 0.9, 0.7),
            Vec3::new(2044.0, 0.9, 0.7),
            false,
            4095u64,
        ),
        (
            Vec3::new(0.0, 0.9, 0.0),
            Vec3::new(3068.0, 0.9, 0.0),
            false,
            4096,
        ),
        (
            Vec3::new(0.0, 0.9, 0.0),
            Vec3::new(358.0, 0.9, 22.0),
            true,
            4097,
        ),
    ];
    for (old, proposed, expect_long, cells) in cases {
        let (x0, x1, z0, z1) = swept_cells(old, proposed);
        let count = ((x1 - x0 + 1) as u64) * ((z1 - z0 + 1) as u64);
        assert_eq!(count, cells, "test geometry covers {cells} cells");
        let agents = [agent(0, 0, old, proposed)];
        let mut positions = [proposed];
        let mut solver = AgentContacts::new();
        let report = solver.resolve(&physics, &agents, &mut positions);
        assert_eq!(
            report.long_moves == 1,
            expect_long,
            "{cells} cells: long_moves {}",
            report.long_moves
        );
        assert_eq!(report.budget_rejected, 0);
        assert_eq!(report.candidates, 0, "single agent has no pairs");
        assert_eq!(positions[0], proposed);
    }
}

/// Total grid-entry limit: past 4 000 000 insertions the remaining agents
/// fall to the long list; here 976 × 4096 = 3 997 696 cells fit, the last
/// 129 agents do not (and 129 > 128 refuses the tick before any mutation).
#[test]
fn c1_total_grid_entry_limit_refuses_without_mutation() {
    let physics = RapierPhysicsWorld::new();
    let old = Vec3::new(0.0, 0.9, 0.0);
    let proposed = Vec3::new(3068.0, 0.9, 0.0);
    assert_eq!(
        {
            let (x0, x1, z0, z1) = swept_cells(old, proposed);
            ((x1 - x0 + 1) as u64) * ((z1 - z0 + 1) as u64)
        },
        4096
    );
    let n = 976 + 129;
    let agents: Vec<ContactAgent> = (0..n).map(|i| agent(i, i as u32, old, proposed)).collect();
    let mut positions: Vec<Vec3> = vec![proposed; n];
    let mut solver = AgentContacts::new();
    let report = solver.resolve(&physics, &agents, &mut positions);
    assert_eq!(report.budget_rejected, 1, "over the long-move limit");
    assert_eq!(
        report.long_moves, 129,
        "agents past the 4 000 000 grid entries fall back"
    );
    assert_eq!(report.candidates, 0, "no pair tested after refusal");
    assert!(
        positions.iter().all(|&p| p == proposed),
        "positions stay untouched on refusal"
    );
}

/// Long-agent count boundary: 128 long movers are resolved (all
/// 128·127/2 pairs), 129 refuse the whole tick without moving anything.
#[test]
fn c1_long_agent_count_boundary_128_ok_129_refused() {
    let physics = RapierPhysicsWorld::new();
    let build = |n: usize| -> (Vec<ContactAgent>, Vec<Vec3>) {
        let mut agents = Vec::with_capacity(n);
        let mut positions = Vec::with_capacity(n);
        for i in 0..n {
            let z = 1000.0 + i as f32 * 200.0;
            let old = Vec3::new(0.0, 0.9, z);
            let proposed = Vec3::new(7000.0, 0.9, z);
            agents.push(agent(i, i as u32, old, proposed));
            positions.push(proposed);
        }
        (agents, positions)
    };

    let (agents, mut positions) = build(128);
    let original = positions.clone();
    let mut solver = AgentContacts::new();
    let report = solver.resolve(&physics, &agents, &mut positions);
    assert_eq!(report.budget_rejected, 0, "128 long agents fit the limit");
    assert_eq!(report.long_moves, 128);
    assert_eq!(report.candidates, 128 * 127 / 2);
    assert_eq!(report.colliding, 0, "agents are 200 m apart in Z");
    assert_eq!(positions, original);

    let (agents, mut positions) = build(129);
    let original = positions.clone();
    let mut solver = AgentContacts::new();
    let report = solver.resolve(&physics, &agents, &mut positions);
    assert_eq!(report.budget_rejected, 1);
    assert_eq!(report.long_moves, 129);
    assert_eq!(report.candidates, 0, "no pair tested after refusal");
    assert_eq!(positions, original, "positions stay untouched");
}

/// Build a world with `long_count` long movers and `short_count` ordinary
/// agents far apart from each other (no grid pairs).
fn budget_scene(long_count: usize, short_count: usize) -> (Vec<ContactAgent>, Vec<Vec3>) {
    let mut agents = Vec::with_capacity(long_count + short_count);
    let mut positions = Vec::with_capacity(agents.capacity());
    for i in 0..long_count {
        let z = 500_000.0 + i as f32 * 100.0;
        let old = Vec3::new(0.0, 0.9, z);
        let proposed = Vec3::new(7000.0, 0.9, z);
        assert!(is_long(old, proposed), "long mover {i}");
        agents.push(agent(agents.len(), agents.len() as u32, old, proposed));
        positions.push(proposed);
    }
    for i in 0..short_count {
        let old = Vec3::new(i as f32 * 5.0, 0.9, 0.0);
        let proposed = old + Vec3::new(0.01, 0.0, 0.0);
        assert!(!is_long(old, proposed), "short mover {i}");
        agents.push(agent(agents.len(), agents.len() as u32, old, proposed));
        positions.push(proposed);
    }
    (agents, positions)
}

/// Fallback pair budget boundary: 128 long × 31 186 short + 128·127/2 =
/// 3 999 936 pairs are tested; one more short agent (4 000 064) refuses the
/// tick before any pair or position change.
#[test]
fn c1_fallback_pair_budget_boundary_4_million() {
    let physics = RapierPhysicsWorld::new();

    let (agents, mut positions) = budget_scene(128, 31_187);
    let original = positions.clone();
    let mut solver = AgentContacts::new();
    let report = solver.resolve(&physics, &agents, &mut positions);
    assert_eq!(report.budget_rejected, 1, "128·31187 + 8128 = 4 000 064 > 4 000 000");
    assert_eq!(report.long_moves, 128);
    assert_eq!(report.candidates, 0);
    assert_eq!(positions, original, "refusal before any mutation");
    drop(agents);
    drop(positions);

    let (agents, mut positions) = budget_scene(128, 31_186);
    let mut solver = AgentContacts::new();
    let report = solver.resolve(&physics, &agents, &mut positions);
    assert_eq!(report.budget_rejected, 0, "128·31186 + 8128 = 3 999 936 fits");
    assert_eq!(report.long_moves, 128);
    assert_eq!(report.candidates, 128 * 31_186 + 128 * 127 / 2);
    assert_eq!(report.colliding, 0);
}
