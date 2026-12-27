//! Plan 93 §3/S1 (wave 93A): continuation after a snapshot must match the
//! continuous run tick for tick.
//!
//! Review 93 §2.2 reproduced a P0 divergence on `factory`, 256 NPC, 60 Hz,
//! combat, no input: saving at tick 32 and loading into a fresh world makes
//! tick 33 differ from the continuous tick 33 (NPC id 229 moved 0.2497 m,
//! `collisions` 721 vs 720 next tick). The suspected mechanism is that the
//! snapshot stores only `position` / `vertical_velocity` / `grounded`
//! (`gwe-sim/src/sim_snapshot.rs:578–585`) and the load calls
//! `set_character_state` (`gwe-physics-rapier/src/lib.rs:2075–2105`), which
//! zeroes `velocity` and `sliding` and clears `support_y = None`; the next
//! move then derives `base_support = pos.y - flat_target`
//! (`gwe-physics-rapier/src/lib.rs:670–673`) and the rise / step / slope /
//! room decision (`:849–886`) can land differently. Motion history is also
//! reset on load (`gwe-sim/src/sim_snapshot.rs:3587`,
//! `gwe-sim/src/sim.rs:2493`).
//!
//! The fix belongs to wave 93C (controller state in the snapshot); the test
//! is expected to stay red until then (plan 93 §9). The positive control
//! (64 + 64, review §2.2 last table row) is here so the repair is checked
//! against both a failing and a passing breakpoint.

use gwe_physics::{CharacterId, PhysicsWorld};
use gwe_sim::sim::{PhysCharacter, SimConfig, WorldSim};

const ROOT: &str = r"D:\Games\GlobalWarRust";
const LEVEL: &str = "factory";
const AGENTS: usize = 256;

fn level_ready(level: &str) -> bool {
    let ok = std::path::Path::new(ROOT)
        .join("gamedata")
        .join("levels")
        .join(level)
        .join("level.cform")
        .is_file();
    if !ok {
        eprintln!("skip: {level} level files are not present under {ROOT}");
    }
    ok
}

/// Review 93 §2.2 profile: factory, 256 NPC, 60 Hz, combat, no input, count
/// budgets 32 and wall-clock budgets 0 (the app's deterministic profile,
/// `gwe-app/src/sim_app.rs:147–160`).
fn config() -> SimConfig {
    SimConfig {
        root: ROOT.to_owned(),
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

#[derive(Debug, PartialEq)]
struct AgentState {
    /// Stable `(id, generation)` from `agent_identity`.
    key: (u32, u32),
    position: [u32; 3],
    velocity: [u32; 3],
}

#[derive(Debug, PartialEq)]
struct PhysicsState {
    character: u32,
    position: [u32; 3],
    vertical_velocity: u32,
    grounded: bool,
}

struct State {
    tick: u64,
    agents: Vec<AgentState>,
    physics: Vec<PhysicsState>,
}

fn bits(v: gwe_core::Vec3) -> [u32; 3] {
    [v.x.to_bits(), v.y.to_bits(), v.z.to_bits()]
}

fn capture(sim: &mut WorldSim) -> State {
    let mut agents: Vec<AgentState> = (0..sim.agent_count())
        .map(|i| AgentState {
            key: sim.agent_identity(i).expect("agent identity"),
            position: bits(sim.agent_position(i).expect("agent position")),
            velocity: bits(sim.agent_velocity(i).expect("agent velocity")),
        })
        .collect();
    agents.sort_unstable_by_key(|a| a.key);
    assert!(
        agents.windows(2).all(|w| w[0].key != w[1].key),
        "agent identities must be unique"
    );
    // Per-character controller state (capsule position, accumulated vertical
    // velocity and grounded flag) straight from the physics world, keyed by
    // the stable character id assigned at spawn.
    let mut physics: Vec<PhysicsState> = {
        let mut query = sim.world.query::<&PhysCharacter>();
        query
            .iter(&sim.world)
            .filter_map(|phys| {
                let state = sim.physics.character_state(CharacterId(phys.0))?;
                Some(PhysicsState {
                    character: phys.0,
                    position: [
                        state.position.x.to_bits(),
                        state.position.y.to_bits(),
                        state.position.z.to_bits(),
                    ],
                    vertical_velocity: state.vertical_velocity.to_bits(),
                    grounded: state.grounded,
                })
            })
            .collect()
    };
    physics.sort_unstable_by_key(|p| p.character);
    State {
        tick: sim.tick,
        agents,
        physics,
    }
}

fn position(p: [u32; 3]) -> [f32; 3] {
    [
        f32::from_bits(p[0]),
        f32::from_bits(p[1]),
        f32::from_bits(p[2]),
    ]
}

fn distance(a: [u32; 3], b: [u32; 3]) -> f32 {
    let (a, b) = (position(a), position(b));
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// Compares the two branches and, on the first mismatch, reports the tick,
/// the largest position delta and the first differing agents / characters.
fn assert_same(context: &str, continuous: &State, loaded: &State) {
    assert_eq!(continuous.tick, loaded.tick, "{context}: tick");
    assert_eq!(
        continuous.agents.len(),
        loaded.agents.len(),
        "{context}: agent count"
    );
    let mut diffs: Vec<String> = Vec::new();
    let mut max_delta = 0.0f32;
    let mut max_key = None;
    assert_eq!(
        continuous.agents.len(),
        loaded.agents.len(),
        "{context}: agent slots"
    );
    for (a, b) in continuous.agents.iter().zip(&loaded.agents) {
        assert_eq!(a.key, b.key, "{context}: agent identity order");
        if a != b {
            let delta = distance(a.position, b.position);
            if delta > max_delta {
                max_delta = delta;
                max_key = Some(a.key);
            }
            if diffs.len() < 8 {
                diffs.push(format!(
                    "agent {:?}: position {:?} vs {:?} (delta {:.4} m), velocity {:?} vs {:?}",
                    a.key, position(a.position), position(b.position), delta, position(a.velocity), position(b.velocity)
                ));
            }
        }
    }
    let agent_diffs = continuous
        .agents
        .iter()
        .zip(&loaded.agents)
        .filter(|(a, b)| a != b)
        .count();
    let mut physics_diffs = 0usize;
    if continuous.physics != loaded.physics {
        for (a, b) in continuous.physics.iter().zip(&loaded.physics) {
            if a != b {
                physics_diffs += 1;
                if diffs.len() < 16 {
                    diffs.push(format!(
                        "character {}: position {:?} vs {:?}, vertical_velocity {} vs {}, grounded {} vs {}",
                        a.character,
                        position(a.position),
                        position(b.position),
                        f32::from_bits(a.vertical_velocity),
                        f32::from_bits(b.vertical_velocity),
                        a.grounded,
                        b.grounded
                    ));
                }
            }
        }
        if continuous.physics.len() != loaded.physics.len() {
            diffs.push(format!(
                "physics characters: {} vs {}",
                continuous.physics.len(),
                loaded.physics.len()
            ));
        }
    }
    if agent_diffs == 0 && physics_diffs == 0 && continuous.physics.len() == loaded.physics.len() {
        return;
    }
    panic!(
        "{context}: tick {} diverges: {agent_diffs} agent(s) and {physics_diffs} physics character(s) differ; \
         largest position delta {:.8} m at {:?}\n  {}",
        continuous.tick,
        max_delta,
        max_key,
        diffs.join("\n  ")
    );
}

/// Negative case (review §2.2, `p033` vs `s033`): save at tick 32, load into
/// a fresh world, tick once — tick 33 must equal the continuous tick 33.
///
/// Expected RED on the current snapshot format (controller state is dropped
/// on load); the divergence is the S1 defect fixed in wave 93C.
#[test]
fn s1_tick_33_after_load_at_32_matches_continuous() {
    if !level_ready(LEVEL) {
        return;
    }
    let config = config();
    let mut continuous = WorldSim::new(&config).expect("build factory world");
    for _ in 0..32 {
        continuous.tick();
    }
    assert_eq!(continuous.tick, 32);
    let snapshot = continuous.save_snapshot().expect("snapshot at tick 32");

    // Branch A: continuous tick 32 -> 33.
    continuous.tick();
    assert_eq!(continuous.tick, 33);
    let expected = capture(&mut continuous);

    // Branch B: fresh world restored from the tick-32 snapshot, same one tick.
    let mut loaded = WorldSim::from_snapshot(&config, &snapshot).expect("restore tick 32");
    assert_eq!(loaded.tick, 32, "loaded world starts at the saved tick");
    loaded.tick();
    assert_eq!(loaded.tick, 33);
    let actual = capture(&mut loaded);

    assert_same(
        "plan 93 S1 (32 -> 33; snapshot continuation after load)",
        &expected,
        &actual,
    );
}

/// Positive control (review §2.2, `p128` vs `s128`): the same breakpoint
/// test at 64 + 64 matched on the reviewed revision. Kept so the 93C fix is
/// checked against a passing boundary as well as the failing 32 -> 33 one.
#[test]
fn s1_positive_control_64_plus_64_matches_continuous_128() {
    if !level_ready(LEVEL) {
        return;
    }
    let config = config();
    let mut continuous = WorldSim::new(&config).expect("build factory world");
    for _ in 0..64 {
        continuous.tick();
    }
    assert_eq!(continuous.tick, 64);
    let snapshot = continuous.save_snapshot().expect("snapshot at tick 64");

    // Branch A: continuous to tick 128.
    for _ in 0..64 {
        continuous.tick();
    }
    assert_eq!(continuous.tick, 128);
    let expected = capture(&mut continuous);

    // Branch B: restore at tick 64, then the same 64 ticks.
    let mut loaded = WorldSim::from_snapshot(&config, &snapshot).expect("restore tick 64");
    assert_eq!(loaded.tick, 64, "loaded world starts at the saved tick");
    for _ in 0..64 {
        loaded.tick();
    }
    assert_eq!(loaded.tick, 128);
    let actual = capture(&mut loaded);

    assert_same(
        "plan 93 S1 positive control (64 + 64)",
        &expected,
        &actual,
    );
}
