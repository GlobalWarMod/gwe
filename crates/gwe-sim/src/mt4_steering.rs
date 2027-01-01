//! Same-tick replay of the immutable world for MT4.1.
use super::*;

fn state(sim: &WorldSim) -> Vec<(Vec3, bool, u32)> {
    sim.agents
        .iter()
        .map(|a| (a.heading, a.motion.intent, a.cur_steps))
        .collect()
}

fn restore(sim: &mut WorldSim, initial: &[(Vec3, bool, u32)]) {
    for (a, &(heading, intent, steps)) in sim.agents.iter_mut().zip(initial) {
        (a.heading, a.motion.intent, a.cur_steps) = (heading, intent, steps);
    }
}

fn bits(v: Vec3) -> [u32; 3] {
    v.to_array().map(f32::to_bits)
}

fn check(sim: &mut WorldSim, reversed: bool) -> (f64, f64) {
    sim.combat_prepare_scan();
    check_prepared(sim, reversed)
}

fn check_prepared(sim: &mut WorldSim, reversed: bool) -> (f64, f64) {
    let initial = state(sim);
    let mut run = |parallel| {
        restore(sim, &initial);
        let start = Instant::now();
        if parallel {
            sim.build_requests_parallel(None);
        } else {
            sim.build_requests_seq();
        }
        let us = start.elapsed().as_secs_f64() * 1e6;
        assert_eq!(sim.requests.len(), sim.agents.len());
        assert!(sim.request_entities.iter().copied().eq(sim.agents.iter().map(|a| a.entity)));
        let result = sim
            .agents
            .iter()
            .zip(&sim.requests)
            .map(|(a, r)| {
                (
                    r.character,
                    bits(r.desired_velocity),
                    bits(a.heading),
                    a.motion.intent,
                    a.cur_steps,
                )
            })
            .collect::<Vec<_>>();
        (us, result)
    };
    let a = run(reversed);
    let b = run(!reversed);
    for (i, (x, y)) in a.1.iter().zip(&b.1).enumerate() {
        assert_eq!(x, y, "tick {} slot {i}", sim.tick);
    }
    restore(sim, &initial);
    if reversed {
        (b.0, a.0)
    } else {
        (a.0, b.0)
    }
}

#[test]
#[ignore = "requires GWE_ROOT and factory, exact steering replay"]
fn real_factory_steering_ab_ba() {
    let ticks = std::env::var("GWE_MT_TEST_TICKS").map_or(128, |v| v.parse::<usize>().unwrap());
    assert!(ticks >= 24);
    let mut sim = WorldSim::new(&SimConfig {
        root: std::env::var("GWE_ROOT").expect("GWE_ROOT is required"),
        level: "factory".into(),
        agents: 10_000,
        combat: true,
        hz: 60,
        nav_budget_us: 0,
        plan_budget_us: 0,
        ..Default::default()
    })
    .expect("factory world");
    let mut serial = Vec::new();
    let mut parallel = Vec::new();
    for tick in 1..=ticks {
        sim.tick();
        let (a, b) = check(&mut sim, tick % 2 == 0);
        if tick > 8 {
            serial.push(a);
            parallel.push(b);
        }
    }
    // Cover panic, retreat, death and closing distance across chunk boundaries.
    for i in [0, 63, 64, 255, 256, sim.agents.len() - 1] {
        let c = &mut sim.agents[i].combat;
        c.alive = true;
        c.last_attacker = Some(2);
        c.retreating = i % 2 == 0;
        c.panic = !c.retreating;
        c.panic_until_tick = sim.tick + 1;
    }
    sim.agents[1].combat.alive = false;
    sim.agents[3].combat.alive = true;
    sim.agents[3].combat.target = Some(2);
    sim.brains.brain_mut(3).unwrap().apply_plan(npc::GOAL_COMBAT, vec![npc::ACT_CLOSE_DISTANCE]);
    sim.agents[2].combat.alive = true;
    check(&mut sim, true);
    // A projectile killed this attacker after perception, before steering.
    sim.combat_kill(2, 0, &mut TickCounters::default());
    assert_eq!(sim.combat.scan_alive[2], 1);
    assert_eq!(sim.combat.steering_alive[2], 0);
    check_prepared(&mut sim, false);
    for a in &mut sim.agents {
        a.combat.panic = false;
        a.combat.retreating = false;
        a.combat.target = None;
    }
    check(&mut sim, false);
    let entity = sim.agents[0].entity;
    sim.world.entity_mut(entity).remove::<Position>();
    sim.pos_valid.fill(0);
    sim.nav = sim_snapshot::WorldNav::new(None);
    check(&mut sim, false);
    fn times(mut numbers: Vec<f64>) -> (f64, f64) {
        numbers.sort_by(f64::total_cmp);
        let n = numbers.len();
        (numbers[(n - 1) / 2], numbers[(95 * n).div_ceil(100) - 1])
    }
    println!(
        "MT4 steering ticks={ticks} threads={} us (p50,p95) serial={:?} parallel={:?}",
        rayon::current_num_threads(),
        times(serial),
        times(parallel)
    );
}

#[test]
#[ignore = "requires GWE_ROOT and factory, one worker vs the session pool"]
fn real_factory_crowd_replay() {
    fn replay(n: usize) -> (Vec<Workload>, Vec<[u64; 5]>, Vec<u8>) {
        let mut sim = WorldSim::new(&SimConfig {
            root: std::env::var("GWE_ROOT").unwrap(),
            level: "factory".into(),
            agents: n,
            combat: true,
            hz: 60,
            nav_budget_us: 0,
            plan_budget_us: 0,
            ..Default::default()
        })
        .unwrap();
        let mut samples = Vec::new();
        let mut commits = Vec::new();
        for _ in 0..48 {
            let c = sim.tick();
            commits.push([c.samples, c.grounded, c.collisions, c.ecs_writes, c.arrivals]);
            samples.push(sim.workload());
        }
        let snapshot = sim.save_snapshot().unwrap();
        // Exercise the noncanonical ID fallback, including a duplicate.
        sim.agents[42].id = sim.agents[0].id;
        sim.agents[42].generation = sim.agents[0].generation;
        samples.push(sim.workload_sample(sim.tick, PlanTick::default(), 0));
        assert_eq!(samples.last().unwrap().unique_agents, n as u64 - 1);
        if n == 10_000 {
            check_sparse_motion(&mut sim);
        }
        (samples, commits, snapshot)
    }

    assert!(rayon::current_num_threads() > 1);
    let single = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
    for n in [10_000, 50_000] {
        let (reference, counters, bytes) = single.install(|| replay(n));
        // The queue spans many chunks and has a partially filled last
        // chunk. Verify that this replay exercises both kinds of slots.
        assert!(reference.iter().any(|w| w.plan_backlog_age_max > 0));
        assert!(reference.iter().any(|w| w.unique_planned_ever > 0));
        let (parallel, commits, result) = replay(n);
        assert_eq!(commits, counters);
        assert_eq!(parallel, reference);
        assert_eq!(bytes.len(), result.len());
        assert_eq!(bytes.iter().zip(&result).position(|(a, b)| a != b), None);
    }
}

// A missing component at a chunk boundary must not shift history updates
// to the next slot. Exercise both the single-thread and overlap paths.
fn check_sparse_motion(sim: &mut WorldSim) {
    let no_pos = CROWD_CHUNK - 1;
    let no_vel = CROWD_CHUNK;
    let airborne = CROWD_CHUNK + 1;
    let left = sim.agents[no_pos].entity;
    let right = sim.agents[no_vel].entity;
    let air = sim.agents[airborne].entity;
    let initial = *sim.world.get::<Position>(air).unwrap();
    sim.build_requests();
    let mut outcomes = sim
        .physics
        .move_characters_batch(&sim.requests, sim.dt)
        .unwrap();
    sim.world.entity_mut(left).remove::<Position>();
    sim.world.entity_mut(right).remove::<Velocity>();
    outcomes[no_pos].grounded = true;
    outcomes[no_pos].velocity = Vec3::X;
    outcomes[no_vel].grounded = true;
    outcomes[no_vel].position.y += 0.1;
    outcomes[airborne].grounded = false;
    outcomes[airborne].position.y += 0.2;
    let mut counts = TickCounters::default();
    sim.step_physics(
        &outcomes,
        &mut counts,
        #[cfg(windows)]
        None,
    );
    assert_eq!(sim.world.get::<Position>(air), Some(&initial));
    sim.commit(&outcomes, &mut counts);
    assert_eq!(counts.ecs_writes, outcomes.len() as u64 - 1);
    assert!(sim.world.get::<Position>(left).is_none());
    assert!(sim.world.get::<Velocity>(right).is_none());
    assert_eq!(sim.world.get::<Velocity>(left).unwrap().0, cv(Vec3::X));
    for (entity, i) in [(right, no_vel), (air, airborne)] {
        assert_eq!(sim.world.get::<Position>(entity).unwrap().0, cv(outcomes[i].position));
    }
}
