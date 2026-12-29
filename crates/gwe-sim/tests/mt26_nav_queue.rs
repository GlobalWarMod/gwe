//! MT26. Measure scheduling policy separately from exact-replay optimizations.
//! Changing the admission limit can change the world from the first extra path.

use gwe_sim::sim::{SimConfig, WorldSim};
use std::time::Instant;

#[test]
#[ignore = "requires GWE_ROOT with Factory, runs two full combat worlds"]
fn factory_navigation_admission() {
    compare([32, 64]);
}

#[test]
#[ignore = "requires GWE_ROOT with Factory, runs two full combat worlds"]
fn mt27_navigation_admission_48() {
    compare([32, 48]);
}

fn compare(quotas: [usize; 2]) {
    let root = std::env::var("GWE_ROOT").expect("set GWE_ROOT to the game root");
    println!(
        "npc,quota,tick,queries,expansions,deferred,retry,pending,age,limits,alive,nav_ms,tick_ms"
    );
    for (agents, ticks) in [(10_000, 420), (50_000, 1200)] {
        let mut worlds = quotas.map(|nav_budget| {
            WorldSim::new(&SimConfig {
                root: root.clone(),
                level: "factory".into(),
                agents,
                hz: 60,
                combat: true,
                nav_budget,
                nav_budget_us: 0,
                plan_budget_us: 0,
                ..SimConfig::default()
            })
            .expect("load Factory")
        });
        let mut total = [0; 2];
        for tick in 1..=ticks {
            // Alternate order to distribute cache and scheduling effects.
            for index in [tick % 2, 1 - tick % 2] {
                let sim = &mut worlds[index];
                let quota = quotas[index];
                let before = sim.times;
                let start = Instant::now();
                let c = sim.tick();
                let elapsed = start.elapsed().as_secs_f64() * 1e3;
                let w = sim.workload();
                assert!(c.nav_queries <= quota as u64);
                assert!(w.nav_waiting <= agents as u64);
                assert!(w.nav_pending_age_max < tick as u64);
                total[index] += c.nav_queries;
                let nav = (sim.times.nav_request_ms - before.nav_request_ms)
                    + (sim.times.nav_paths_ms - before.nav_paths_ms)
                    + (sim.times.nav_follow_ms - before.nav_follow_ms);
                println!(
                    "{agents},{quota},{tick},{},{},{},{},{},{},{},{},{nav:.6},{elapsed:.6}",
                    c.nav_queries,
                    c.nav_expansions,
                    c.nav_prep_deferred,
                    c.nav_retry_wait,
                    w.nav_waiting,
                    w.nav_pending_age_max,
                    c.nav_fail_budget,
                    w.agents_alive,
                );
            }
        }
        assert!(total.iter().all(|&count| count > 0), "no path queries");
    }
}
