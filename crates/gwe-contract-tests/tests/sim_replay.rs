//! Plan 93 D1/D2 on a real `WorldSim` (factory, 256 NPC, 60 Hz, combat).
//!
//! Skipped with an explicit message when the level data is absent (`GWE_ROOT`
//! unset or no `factory/level.cform`), like `plan93_s1.rs`.

use gwe_contract_tests::{
    capture_sim, first_divergence, first_run_divergence, AgentKey, Diff, RunDivergence, Scalar,
    StateHash, TickJournal, TickSnapshot,
};
use gwe_sim::attitude::Attitude;
use gwe_sim::sim::{SimConfig, WorldSim};

const LEVEL: &str = "factory";
const AGENTS: usize = 256;

fn game_root() -> Option<String> {
    let root = std::env::var("GWE_ROOT").ok()?;
    let probe = std::path::Path::new(&root)
        .join("gamedata")
        .join("levels")
        .join(LEVEL)
        .join("level.cform");
    if probe.is_file() {
        Some(root)
    } else {
        eprintln!("skip: {LEVEL} level files are not present under {root} (set GWE_ROOT)");
        None
    }
}

fn config(root: &str) -> SimConfig {
    SimConfig {
        root: root.to_owned(),
        level: LEVEL.to_owned(),
        agents: AGENTS,
        hz: 60,
        combat: true,
        plan_budget: 32,
        plan_budget_us: 0,
        nav_budget: 32,
        nav_budget_us: 0,
        ..SimConfig::default()
    }
}

fn world_u64(snapshot: &TickSnapshot, name: &str) -> u64 {
    snapshot
        .world
        .iter()
        .find(|field| field.name == name)
        .map(|field| match field.value {
            Scalar::U64(value) => value,
            _ => panic!("{name} is not a u64 field"),
        })
        .unwrap_or_else(|| panic!("missing world field {name}"))
}

fn record(sim: &mut WorldSim, ticks: u64) -> (Vec<TickSnapshot>, TickJournal) {
    let mut journal = TickJournal::new(ticks as usize);
    let mut snapshots = Vec::new();
    for _ in 0..ticks {
        sim.tick();
        let snapshot = capture_sim(sim);
        snapshot.validate().expect("captured state must be canonical");
        journal.push_snapshot(&snapshot);
        snapshots.push(snapshot);
    }
    assert!(
        snapshots
            .iter()
            .any(|snapshot| world_u64(snapshot, "workload.moved") > 0),
        "the run must contain expected actions (agents moved)"
    );
    (snapshots, journal)
}

#[test]
fn identical_runs_produce_identical_tick_hashes() {
    let Some(root) = game_root() else {
        return;
    };
    let mut first = WorldSim::new(&config(&root)).expect("build factory world");
    let mut second = WorldSim::new(&config(&root)).expect("build factory world");
    assert_eq!((first.agent_count(), second.agent_count()), (AGENTS, AGENTS));

    let (run_a, journal_a) = record(&mut first, 32);
    let (run_b, journal_b) = record(&mut second, 32);

    assert_eq!(journal_a.len(), 32);
    assert_eq!(journal_a.first_mismatch(&journal_b), None);
    assert_eq!(first_run_divergence(&run_a, &run_b), None);

    let hashes: Vec<StateHash> = journal_a.entries().map(|entry| entry.hash).collect();
    assert_eq!(hashes, journal_b.entries().map(|entry| entry.hash).collect::<Vec<_>>());
    assert_ne!(hashes.first(), hashes.last(), "state must change over the run");
}

#[test]
fn snapshot_continuation_converges_at_tick_33() {
    let Some(root) = game_root() else {
        return;
    };
    let cfg = config(&root);
    let mut continuous = WorldSim::new(&cfg).expect("build factory world");
    for _ in 0..32 {
        continuous.tick();
    }
    assert_eq!(continuous.tick, 32);
    let snapshot = continuous.save_snapshot().expect("snapshot at tick 32");

    continuous.tick();
    let expected = capture_sim(&mut continuous);
    assert_eq!(expected.tick, 33);

    let mut loaded = WorldSim::from_snapshot(&cfg, &snapshot).expect("restore tick 32");
    assert_eq!(loaded.tick, 32);
    loaded.tick();
    let actual = capture_sim(&mut loaded);
    assert_eq!(actual.tick, 33);

    // Continuation state (plan 93 §5 D2 item 3): run-accumulated aggregates
    // are diagnostics of the finished run, not state to continue from, and the
    // motion filter is not restored by the snapshot yet.
    let expected_continuation = expected.filtered(is_continuation_field);
    let actual_continuation = actual.filtered(is_continuation_field);
    let divergence = first_run_divergence(
        std::slice::from_ref(&expected_continuation),
        std::slice::from_ref(&actual_continuation),
    );
    assert!(
        divergence.is_none(),
        "tick 33 after snapshot diverges: {divergence:?}"
    );
    assert_eq!(expected_continuation.hash(), actual_continuation.hash());

    // The full state may differ only in the documented limitations; the
    // detector names the first one.
    if let Some(diff) = first_divergence(&expected, &actual) {
        assert!(
            is_known_post_restore_difference(&diff),
            "unexpected tick-33 difference after restore: {diff}"
        );
    }
}

/// Fields that belong to the continuation state (a restored run must match
/// the continuous one). Excludes run-accumulated aggregates and the motion
/// filter `actual_speed`, which `reset_motion_tracking` resets on load
/// (`sim.rs:2493`, `sim_snapshot.rs` digest already masks such counters).
fn is_continuation_field(agent: Option<AgentKey>, field: &str) -> bool {
    match agent {
        Some(_) => field != "actual_speed",
        None => !is_run_aggregate(field),
    }
}

fn is_known_post_restore_difference(diff: &Diff) -> bool {
    match diff.agent {
        Some(_) => diff.field == "actual_speed",
        None => is_run_aggregate(&diff.field),
    }
}

fn is_run_aggregate(field: &str) -> bool {
    field.starts_with("counters.")
        || field.starts_with("contacts.total.")
        || matches!(
            field,
            "workload.planned_ever"
                | "workload.unique_planned_ever"
                | "workload.plan_external"
                | "workload.plan_eligible"
        )
}

#[test]
fn deliberate_corruption_is_caught_on_its_tick() {
    let Some(root) = game_root() else {
        return;
    };
    let cfg = config(&root);

    // Canonical-level tamper: one agent field on tick 5 only, normal again on
    // tick 6. The detector must report tick 5, that agent and that field.
    let mut sim = WorldSim::new(&cfg).expect("build factory world");
    let (baseline, _) = record(&mut sim, 8);
    let mut tampered = baseline.clone();
    let victim = tampered[4].agents[0].key;
    let field = tampered[4].agents[0]
        .fields
        .iter_mut()
        .find(|field| field.name == "position.x")
        .expect("position.x field");
    match field.value {
        Scalar::F32(bits) => field.value = Scalar::F32((f32::from_bits(bits) + 1.0).to_bits()),
        _ => panic!("position.x must be an F32 field"),
    }
    match first_run_divergence(&baseline, &tampered) {
        Some(RunDivergence::State(diff)) => {
            assert_eq!(diff.tick, 5);
            assert_eq!(diff.agent, Some(victim));
            assert_eq!(diff.field, "position.x");
        }
        other => panic!("expected a tick-5 state divergence, got {other:?}"),
    }

    // Live-world tamper: perturb the real simulation between ticks 4 and 5
    // through the public API (`set_agent_attitude`) and compare the runs.
    let mut baseline_sim = WorldSim::new(&cfg).expect("build factory world");
    let mut perturbed_sim = WorldSim::new(&cfg).expect("build factory world");
    let victim = baseline_sim.agent_identity(0).expect("agent 0");
    let (mut run_a, mut run_b) = (Vec::new(), Vec::new());
    for tick in 1..=8u64 {
        baseline_sim.tick();
        perturbed_sim.tick();
        run_a.push(capture_sim(&mut baseline_sim));
        run_b.push(capture_sim(&mut perturbed_sim));
        if tick == 4 {
            assert!(perturbed_sim.set_agent_attitude(0, Attitude::Hostile));
        }
    }
    match first_run_divergence(&run_a, &run_b) {
        Some(divergence) => {
            assert_eq!(divergence.tick(), 5, "caught at the wrong tick: {divergence}");
            if let RunDivergence::State(diff) = &divergence {
                assert!(
                    diff.agent == Some(victim) || diff.agent.is_none(),
                    "unexpected agent in {diff}"
                );
            }
        }
        None => panic!("perturbed run was not detected"),
    }
}
