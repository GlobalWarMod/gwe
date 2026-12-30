//! Run the real shared Rapier world and local controller. Compare every
//! committed tick, including the intermediate poses of a catch-up frame.
use super::*;
use crate::{player, player_frame::WorldInput};

#[derive(Debug, PartialEq)]
struct Commit {
    tick: u64,
    pose: [f32; 3],
    velocity: [f32; 3],
    agents: Vec<(Option<gwe_core::Vec3>, f32, bool)>,
    hits: u64,
    damage: f64,
}

fn replay(root: &str, fps: u32, perturb: bool) -> Vec<Commit> {
    let mut rt = SimRuntime::new_with_combat(root, "labx8", 32, true).unwrap();
    let pos = rt.sim.agent_position(0).unwrap();
    let mut pl = player::spawn_player(
        &mut rt.sim.physics,
        &player::PlayerConfig::default(),
        gwe_render::ViewFocus {
            center: glam::Vec3::new(pos.x, pos.y, pos.z),
            radius: 32.,
        },
    )
    .unwrap();
    let mut log = Vec::new();
    let mut frames = 0;
    while rt.ticks() < 240 {
        frames += 1;
        assert!(frames < 700);
        let plan = rt.schedule_paced(1.0 / fps as f32, false, fps);
        let inputs = WorldInput {
            prop: None,
            player: Some(&mut pl),
            actor: None,
            host: None,
            cull: None,
            environment: None,
            auto: Some(true),
            input: Default::default(),
        };
        rt.run_ticks_observed(&plan, Some(inputs), None, None, |tick, sim, player| {
            let p = &player.unwrap().controller.player;
            log.push(Commit {
                tick,
                pose: p.position.to_array(),
                velocity: p.velocity.to_array(),
                agents: (0..sim.agent_count())
                    .map(|i| (sim.agent_position(i), sim.agent_hp(i), sim.agent_alive(i)))
                    .collect(),
                hits: sim.counters.hits,
                damage: sim.counters.damage_total,
            });
            // A confirmed external command arrives between ticks 30 and 31.
            if tick == 30 {
                let amount = if perturb { 4.0 } else { 5.0 };
                assert!(sim.apply_net_damage(0, amount).is_some());
            }
        })
        .unwrap();
        assert_eq!(pl.player_clock().accumulator(), plan.remainder);
    }
    assert_eq!(rt.dropped_steps(), 0);
    assert_ne!(log[0].pose, log[239].pose);
    log.truncate(240);
    log
}

fn divergence(a: &[Commit], b: &[Commit]) -> Option<u64> {
    a.iter()
        .zip(b)
        .find(|(x, y)| x != y)
        .map(|(x, _)| x.tick)
        .or_else(|| (a.len() != b.len()).then_some(a.len().min(b.len()) as u64 + 1))
}

#[test]
fn paced_world_balances_ten_seconds_including_jitter_and_overload() {
    for cap in [10, 15, 20, 30, 60, 144] {
        let mut clock = FixedClock::new(60, 4);
        for frame in 0..10 * cap {
            let jitter = if frame % 2 == 0 { -0.001 } else { 0.001 };
            clock.schedule_paced(1.0 / cap as f32 + jitter, PausePolicy::Run, cap);
        }
        assert!(clock.tick().abs_diff(600) <= 1, "cap={cap}");
        assert_eq!(clock.dropped_steps(), 0);
        let previous = clock.remainder();
        let stalled = clock.schedule_paced(1.0, PausePolicy::Run, cap);
        assert!(stalled.steps <= 7 && stalled.clipped_time > 0.0 && stalled.dropped_steps > 0);
        let accounted =
            stalled.steps as f64 * stalled.step + stalled.remainder + stalled.lost_time();
        assert!((1.0 + previous - accounted).abs() < 1e-6);
    }
}

#[test]
#[ignore = "requires labx8 level assets"]
fn tick_tape_matches_live_rapier_at_10_15_20_30_60_144() {
    let root = std::env::var("GWE_TEST_ROOT").expect("real asset root");
    let baseline = replay(&root, 60, false);
    for fps in [30, 144, 15, 60, 10, 20] {
        let start = Instant::now();
        let other = replay(&root, fps, false);
        let first = divergence(&baseline, &other);
        eprintln!(
            "tape fps={fps} ticks={} mismatch={first:?} elapsed_ms={:.2} damage={} hits={}",
            other.len(),
            start.elapsed().as_secs_f64() * 1000.,
            other[239].damage,
            other[239].hits
        );
        assert_eq!(first, None, "first divergent tick at {fps} fps");
    }
    let different = replay(&root, 30, true);
    assert_eq!(divergence(&baseline, &different), Some(31));
}
