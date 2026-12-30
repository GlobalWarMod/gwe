//! Same-tick AB/BA replay of the actual inputs delivered by the player-world
//! simulation. Both searches run against the same immutable scene, including
//! real wall and ground queries. No synthetic replacement if factory is missing.
use super::*;
use crate::agent_contacts::AgentContacts;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Comparison {
    Grid,
    Components,
    Movers,
    Storage,
    Projection,
    CellUpdates,
}

fn compare(agents: usize, mode: Comparison) {
    let components = mode != Comparison::Grid;
    let movers = matches!(
        mode,
        Comparison::Movers | Comparison::Storage | Comparison::Projection | Comparison::CellUpdates
    );
    let storage = mode == Comparison::Storage;
    let mut world = WorldSim::new(&SimConfig {
        root: std::env::var("GWE_ROOT").expect("GWE_ROOT is required"),
        level: "factory".into(),
        agents,
        combat: true,
        hz: 60,
        nav_budget_us: 0,
        plan_budget_us: 0,
        ..Default::default()
    })
    .expect("factory world");
    let mut reference = AgentContacts::new();
    reference.test_grid_mode(components);
    reference.test_component_mode(movers && mode != Comparison::Projection);
    let mut workers = AgentContacts::new();
    workers.test_grid_mode(true);
    workers.test_component_mode(components);
    if movers {
        workers.test_movers();
    }
    if storage {
        reference.test_sparse_only();
        reference.test_movers();
    }
    if mode == Comparison::CellUpdates {
        reference.test_movers();
    }
    let mut serial = Vec::new();
    let mut parallel = Vec::new();
    let mut largest = 0;
    let mut max_watch = 0;
    let mut scratch = 0;
    let mut ranges = 0;
    let mut sampled = 0;
    // With sparse spawns no two independent groups may meet in the
    // initial 96 ticks. Keep the explicit benchmark length authoritative.
    let default_ticks = if components && agents == 256 { 1085 } else { 96 };
    let ticks = std::env::var("GWE_MT_TEST_TICKS")
        .map_or(default_ticks, |v| v.parse::<usize>().unwrap());
    assert!(ticks >= 24);
    for tick in 1..=ticks {
        if mode == Comparison::CellUpdates {
            reference.test_rebuild_grid();
        }
        world.tick();
        if world.contact_agents.is_empty() || world.contact_last.moved == 0 {
            continue;
        }
        let solve = |solver: &mut AgentContacts| {
            let mut end: Vec<_> = world.contact_agents.iter().map(|a| a.proposed).collect();
            let start = Instant::now();
            let report = solver.resolve_game(&world.physics, &world.contact_agents, &mut end);
            (start.elapsed().as_secs_f64() * 1000., report, end)
        };
        let (a, b) = if tick % 2 == 0 {
            (solve(&mut reference), solve(&mut workers))
        } else {
            let b = solve(&mut workers);
            (solve(&mut reference), b)
        };
        assert_eq!(a.1, b.1, "report at tick {tick}");
        assert_eq!(a.1, world.contact_last, "live report at tick {tick}");
        for (i, (x, y)) in a.2.iter().zip(b.2.iter()).enumerate() {
            assert_eq!(
                x.to_array().map(f32::to_bits),
                y.to_array().map(f32::to_bits),
                "position at tick {tick} agent {i}"
            );
        }
        let (count, bytes) = reference.test_grid_equivalence(&workers);
        let count = if components {
            workers.test_group_count()
        } else {
            count
        };
        assert!(bytes <= 17 * 1024 * 1024);
        scratch = scratch.max(bytes);
        ranges = ranges.max(count);
        if count > 0 {
            sampled += 1;
        }
        if tick > 8 {
            serial.push(a.0);
            parallel.push(b.0);
            let stats = reference.scratch_stats();
            largest = largest.max(stats.max_component);
            max_watch = max_watch.max(stats.watch_len);
        }
    }
    if storage {
        assert_eq!(reference.test_direct_bytes(), 0);
        let bytes = workers.test_direct_bytes();
        assert_eq!(bytes > 0, agents >= 4096);
        assert!(bytes <= 2 * 1024 * 1024);
        assert_eq!(reference.scratch_stats(), workers.scratch_stats());
        println!("MT3 storage n={agents} direct_bytes={bytes} A=sparse B=direct");
    }
    assert!(serial.len() >= 8);
    if rayon::current_num_threads() > 1 {
        assert!(sampled > 0, "parallel route never ran, watch={max_watch}");
    }
    let (a, b) = if storage {
        ("sparse", "direct")
    } else if mode == Comparison::CellUpdates {
        ("rebuild", "updates")
    } else {
        ("serial", "parallel")
    };
    println!("MT3 factory n={agents} width={} ranges={ranges} sampled={sampled} scratch={scratch} largest={largest} watch={max_watch} resolve_ms (p50,p95) {a}={:?} {b}={:?}",
        rayon::current_num_threads(),times(serial),times(parallel));
}

#[test]
#[ignore = "requires GWE_ROOT and factory, cell updates vs full rebuild"]
fn real_factory_cell_updates_ab_ba() {
    for n in [10_000, 50_000] {
        compare(n, Comparison::CellUpdates);
    }
}

#[test]
#[ignore = "requires GWE_ROOT and factory, exact pair-order and position replay"]
fn real_factory_grid_ab_ba() {
    for n in [256, 1024, 2048, 4096, 10_000] {
        compare(n, Comparison::Grid);
    }
}

#[test]
#[ignore = "requires GWE_ROOT and factory, exact contact component replay"]
fn real_factory_components_ab_ba() {
    for n in [256, 4096, 10_000] {
        compare(n, Comparison::Components);
    }
}

#[test]
#[ignore = "requires GWE_ROOT and factory, exact shared-neighbour replay"]
fn real_factory_movers_ab_ba() {
    for n in [256, 4096, 10_000] {
        compare(n, Comparison::Movers);
    }
}

#[test]
#[ignore = "requires GWE_ROOT and factory, exact contact grid storage comparison"]
fn real_factory_storage_ab_ba() {
    for n in [256, 4096, 10_000] {
        compare(n, Comparison::Storage);
    }
}

#[test]
#[ignore = "requires GWE_ROOT and factory, exact pair-order replay at 50000 NPCs"]
fn real_factory_large_grid_ab_ba() {
    compare(50_000, Comparison::Grid);
}

#[test]
#[ignore = "requires GWE_ROOT and factory, serial vs shared-anchor parallel projection"]
fn real_factory_large_projection_ab_ba() {
    for n in [10_000, 50_000] {
        compare(n, Comparison::Projection);
    }
}

fn times(mut numbers: Vec<f64>) -> (f64, f64) {
    numbers.sort_by(f64::total_cmp);
    let n = numbers.len();
    (numbers[(n - 1) / 2], numbers[(95 * n).div_ceil(100) - 1])
}

// Isolate the ECS write from physics, contacts and the history pass. Replay
// a fixed real result vector in both orders, warming both queries first.
#[test]
#[ignore = "requires GWE_ROOT and factory, keyed vs streamed movement writes"]
fn real_factory_grounded_ab_ba() {
    let n = 50_000;
    let mut sim = WorldSim::new(&SimConfig {
        root: std::env::var("GWE_ROOT").expect("GWE_ROOT is required"),
        level: "factory".into(),
        agents: n,
        combat: true,
        nav_budget_us: 0,
        plan_budget_us: 0,
        ..Default::default()
    }).unwrap();
    for _ in 0..30 {
        sim.tick();
    }
    let outcomes = sim.physics.move_characters_batch(&sim.requests, sim.dt).unwrap();
    assert_eq!(outcomes.len(), n);
    let mut writes = vec![MotionWrite::Deferred; n];
    let mut keyed = Vec::new();
    let mut streamed = Vec::new();
    for trial in 0..108 {
        for dense in [trial % 2 == 0, trial % 2 != 0] {
            writes.fill(MotionWrite::Deferred);
            let mut pt = PhysicsTick::default();
            let start = Instant::now();
            if dense {
                store_grounded(
                    &mut sim.world, &sim.request_entities, &outcomes, &mut writes, &mut pt,
                    &mut sim.pending_resnap,
                );
            } else {
                let mut state = sim.world.query::<(Option<&mut Position>, Option<&mut Velocity>)>();
                let mut query = state.query_mut(&mut sim.world);
                for (i, out) in outcomes.iter().enumerate() {
                    if pt.record_grounded(out) {
                        let (pos, vel) = query.get_mut(sim.agents[i].entity).unwrap_or_default();
                        writes[i] = store_motion(pos, vel, out);
                    }
                }
            }
            let ms = start.elapsed().as_secs_f64() * 1000.;
            if trial >= 8 {
                assert!(pt.grounded > 0);
                for (write, out) in writes.iter().zip(&outcomes) {
                    if out.grounded && out.error.is_none() {
                        assert!(matches!(write, MotionWrite::Written(prev) if *prev == out.position));
                    } else {
                        assert!(matches!(write, MotionWrite::Deferred));
                    }
                }
                std::hint::black_box(pt);
                if dense { streamed.push(ms); } else { keyed.push(ms); }
            }
        }
    }
    println!("MT3 factory n={n} write_ms (p50,p95) keyed={:?} streamed={:?}",
        times(keyed), times(streamed));
}
