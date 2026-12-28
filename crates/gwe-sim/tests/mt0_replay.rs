//! Plan 62 MT0.3. Opt-in because it requires the factory assets. Never
//! silently substitutes a different level or treats missing data as a pass.

use gwe_sim::agent_contacts::ContactReport;
use gwe_sim::sim::{SimConfig, Workload, WorldSim};

type Identity = (u32, u32);

#[derive(Debug, PartialEq)]
struct Agent {
    key: Identity,
    removed: bool,
    position: Option<[u32; 3]>,
    velocity: Option<[u32; 3]>,
    goal: Option<[u32; 3]>,
    path_nodes: usize,
    nav_pending: bool,
    nav_ticket: u64,
    alive: bool,
    hp: u32,
    ammo: u32,
    target: Option<Identity>,
}

struct Tick {
    agents: Vec<Agent>,
    contacts: ContactReport,
    work: Workload,
}

fn capture(sim: &WorldSim) -> Tick {
    let identity = |i| sim.agent_identity(i).expect("valid slot");
    let xyz = |v: gwe_core::Vec3| [v.x.to_bits(), v.y.to_bits(), v.z.to_bits()];
    let mut agents: Vec<_> = (0..sim.agent_count())
        .map(|i| Agent {
            key: identity(i),
            removed: sim.agent_removed(i),
            position: sim.agent_position(i).map(xyz),
            velocity: sim.agent_velocity(i).map(xyz),
            goal: sim.agent_goal(i).map(xyz),
            path_nodes: sim.agent_path_nodes(i),
            nav_pending: sim.agent_nav_pending(i),
            nav_ticket: sim.agent_nav_ticket(i),
            alive: sim.agent_alive(i),
            hp: sim.agent_hp(i).to_bits(),
            ammo: sim.agent_ammo(i),
            target: sim.agent_combat_target(i).map(identity),
        })
        .collect();
    agents.sort_unstable_by_key(|agent| agent.key);
    assert!(agents.windows(2).all(|pair| pair[0].key != pair[1].key));
    Tick {
        agents,
        contacts: sim.last_contact_report(),
        work: sim.workload(),
    }
}

fn replay(config: &SimConfig, width: usize) -> Vec<Tick> {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(width)
        .build()
        .unwrap();
    pool.install(|| {
        assert_eq!(rayon::current_num_threads(), width);
        let mut sim = WorldSim::new(config).expect("factory assets required");
        assert_eq!(sim.agent_count(), config.agents);
        assert!(sim.nav_available() && sim.combat_enabled());
        let (id, generation) = sim.agent_identity(0).unwrap();
        (1..=64)
            .map(|tick| {
                // Scripted commands are injected before their target tick.
                match tick {
                    9 => assert!(sim.remove_agent(0)),
                    12 => {
                        assert!(sim.respawn_agent(0, None));
                        assert_eq!(sim.agent_identity(0), Some((id, generation + 1)));
                    }
                    _ => {}
                }
                sim.tick();
                capture(&sim)
            })
            .collect()
    })
}

fn compare_replays(agents: usize) {
    let config = SimConfig {
        root: std::env::var("GWE_ROOT").expect("set GWE_ROOT to the game root"),
        level: "factory".into(),
        agents,
        combat: true,
        hz: 60,
        plan_budget_us: 0,
        nav_budget_us: 0,
        ..SimConfig::default()
    };
    let baseline = replay(&config, 1);
    assert!(baseline.iter().any(|t| t.contacts.candidates > 0));
    assert!(baseline.iter().any(|t| t.work.moved > 0));
    for width in [1, 4] {
        let other = replay(&config, width);
        assert_eq!(other.len(), baseline.len());
        for (i, (a, b)) in baseline.iter().zip(other).enumerate() {
            let tick = i + 1;
            assert_eq!(a.agents.len(), b.agents.len());
            for (left, right) in a.agents.iter().zip(b.agents) {
                assert_eq!(
                    *left, right,
                    "commit tick={tick} T={width} id={:?}",
                    left.key
                );
            }
            assert_eq!(a.contacts, b.contacts, "contacts tick={tick} T={width}");
            assert_eq!(a.work, b.work, "workload tick={tick} T={width}");
        }
    }
}

#[test]
#[ignore = "requires GWE_ROOT with factory, explicit MT0 correctness run"]
fn factory_256_replays_the_same_commits_across_pool_widths() {
    compare_replays(256);
}

#[test]
#[ignore = "requires GWE_ROOT with factory, explicit MT0 stress run"]
fn factory_10k_replays_the_same_commits_across_pool_widths() {
    compare_replays(10_000);
}

#[test]
#[ignore = "requires GWE_ROOT with factory, explicit scalar versus SIMD replay"]
fn factory_30k_replays_listener_commits_across_pool_widths() {
    compare_replays(30_000);
}

#[test]
#[ignore = "requires GWE_ROOT with factory, explicit MT0 lifecycle run"]
fn factory_lifecycle_save_breaks_8_through_13() {
    let config = SimConfig {
        root: std::env::var("GWE_ROOT").expect("set GWE_ROOT to the game root"),
        level: "factory".into(),
        agents: 256,
        combat: true,
        hz: 60,
        plan_budget_us: 0,
        nav_budget_us: 0,
        ..SimConfig::default()
    };
    let mut baseline = WorldSim::new(&config).unwrap();
    let mut warm = WorldSim::new(&config).unwrap();
    let command = |sim: &mut WorldSim, tick| match tick {
        9 => assert!(sim.remove_agent(0)),
        12 => assert!(sim.respawn_agent(0, None)),
        _ => {}
    };
    for _ in 0..32 {
        warm.tick();
    }
    for tick in 1..=13 {
        command(&mut baseline, tick);
        baseline.tick();
        if tick < 8 {
            continue;
        }
        let bytes = baseline.save_snapshot().unwrap();
        let mut clean = WorldSim::from_snapshot(&config, &bytes).unwrap();
        warm.load_snapshot(&bytes).unwrap();
        let expected = capture(&baseline).agents;
        for sim in [&clean, &warm] {
            assert_eq!(capture(sim).agents, expected, "load after {tick}");
            assert_eq!(sim.agent_snapshot_pair(0).is_none(), (9..12).contains(&tick));
        }
        for step in (tick + 1)..=16 {
            for sim in [&mut clean, &mut warm] {
                command(sim, step);
                sim.tick();
            }
            assert_eq!(capture(&clean).agents, capture(&warm).agents, "cut {tick} step {step}");
        }
    }
}

#[test]
#[ignore = "requires GWE_ROOT with labx8 and partial spawn capacity"]
fn labx8_partial_spawn_restores_from_original_request() {
    let config = SimConfig {
        root: std::env::var("GWE_ROOT").expect("set GWE_ROOT to the game root"),
        level: "labx8".into(),
        agents: 30_000,
        allow_overlap_spawn: false,
        plan_budget_us: 0,
        nav_budget_us: 0,
        ..SimConfig::default()
    };
    let mut sim = WorldSim::new(&config).unwrap();
    assert!((1..config.agents).contains(&sim.agent_count()));
    let mut restored = WorldSim::from_snapshot(&config, &sim.save_snapshot().unwrap()).unwrap();
    sim.tick();
    restored.tick();
    assert_eq!(capture(&sim).agents, capture(&restored).agents);
}
