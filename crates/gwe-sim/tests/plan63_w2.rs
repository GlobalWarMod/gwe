//! Plan 63/W2: a long trajectory must not expand the contact grid into the
//! rectangle area it sweeps; the grid checks bounds before enumeration, falls
//! back to exact pair tests for rare long moves and refuses deterministically
//! past the fallback budget.

use gwe_physics::{BodyDesc, CharacterId, ColliderShape, PhysicsWorld, Vec3};
use gwe_physics_rapier::RapierPhysicsWorld;
use gwe_sim::agent_contacts::{
    AgentContacts, ContactAgent, AGENT_HALF_HEIGHT, AGENT_RADIUS, MAX_CORRECTION_M,
};

fn flat_world(half_x: f32) -> RapierPhysicsWorld {
    let mut world = RapierPhysicsWorld::new();
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(half_x, 0.5, 60.0))
                .at(Vec3::new(0.0, -0.5, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    physics_step(&mut world);
    world
}

/// Flushes the newly added static geometry into the broad phase so raycasts
/// and capsule queries see the floor.
fn physics_step(world: &mut RapierPhysicsWorld) {
    world.step(1.0 / 60.0);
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

#[test]
fn w2_ten_kilometre_step_falls_back_exactly_without_grid_explosion() {
    let physics = flat_world(6000.0);
    let mut solver = AgentContacts::new();
    // Agent 0 jumps 10 km in one tick (600 000 cells along X); agent 1 sits
    // far away: before the fix the grid inserted ~22.2 million cells (~170 MiB).
    let old_a = Vec3::new(-5000.0, 0.9, 0.0);
    let new_a = Vec3::new(5000.0, 0.9, 0.0);
    let b = Vec3::new(0.0, 0.9, 40.0);
    let agents = [
        agent(0, 0, old_a, new_a),
        agent(1, 1, b, b),
    ];
    let mut positions = [new_a, b];
    let t = std::time::Instant::now();
    let report = solver.resolve(&physics, &agents, &mut positions);
    assert!(t.elapsed().as_secs_f64() < 2.0, "long step resolved fast");
    assert_eq!(report.long_moves, 1, "the 10 km step uses the fallback");
    assert_eq!(report.budget_rejected, 0);
    assert_eq!(report.invalid_inputs, 0);
    // The exact fallback tested the pair (long agent against every other
    // agent), no pair was dropped.
    assert_eq!(report.candidates, 1, "one exact pair tested");
    assert!(positions.iter().all(|p| p.is_finite()));
}

#[test]
fn w2_long_crossing_move_is_stopped_at_contact_time() {
    let physics = flat_world(6000.0);
    let mut solver = AgentContacts::new();
    // Agent 0 sweeps 4000 m through stationary agent 1 at the origin (its
    // swept rectangle is over the per-agent cell budget).
    let old_a = Vec3::new(-2000.0, 1.0, 0.0);
    let new_a = Vec3::new(2000.0, 1.0, 0.0);
    let b = Vec3::new(0.0, 1.0, 0.0);
    let agents = [agent(0, 0, old_a, new_a), agent(1, 1, b, b)];
    let mut positions = [new_a, b];
    let report = solver.resolve(&physics, &agents, &mut positions);
    assert_eq!(report.long_moves, 1);
    assert_eq!(report.budget_rejected, 0);
    assert_eq!(report.crossing, 1, "the pass-through pair is stopped");
    // The retreat from the proposed 2000 m position is capped by the
    // per-agent correction budget (never more than MAX_CORRECTION_M), so the
    // agent ends just before the proposed end, not 4 km back or at 2000 m.
    let retreat = new_a.x - positions[0].x;
    assert!(
        retreat > 0.0 && retreat <= MAX_CORRECTION_M + 0.01,
        "retreat {retreat} within the correction budget"
    );
    assert_eq!(positions[1], b, "stationary side never yields");
}

#[test]
fn w2_invalid_coordinates_are_counted_not_paired() {
    let physics = flat_world(60.0);
    let mut solver = AgentContacts::new();
    let a = Vec3::new(0.0, 0.9, 0.0);
    let bad = Vec3::new(f32::NAN, 0.9, 0.0);
    let far = Vec3::new(1.0e9, 0.9, 0.0);
    let c = Vec3::new(1.0, 0.9, 0.0);
    let agents = [
        agent(0, 0, a, bad),
        agent(1, 1, a, far),
        agent(2, 2, c, c),
    ];
    let mut positions = [bad, far, c];
    let report = solver.resolve(&physics, &agents, &mut positions);
    assert_eq!(report.invalid_inputs, 2, "NaN and out-of-range excluded");
    assert_eq!(report.long_moves, 0);
    assert_eq!(report.budget_rejected, 0);
    assert_eq!(report.candidates, 0);
    // Excluded positions are untouched (consistent state, no NaN physics).
    assert!(positions[0].x.is_nan());
    assert_eq!(positions[1], far);
    assert_eq!(positions[2], c);
}

#[test]
fn w2_too_many_long_moves_are_refused_without_mutating_positions() {
    let physics = RapierPhysicsWorld::new();
    let mut solver = AgentContacts::new();
    // More long moves than the fallback budget: the resolution is refused
    // before any pair test or mutation, with a diagnostic counter.
    let n = 129usize;
    let mut agents = Vec::with_capacity(n);
    let mut positions = Vec::with_capacity(n);
    let mut old_positions = Vec::with_capacity(n);
    for i in 0..n {
        let old = Vec3::new(i as f32 * 0.1, 0.9, 0.0);
        let proposed = Vec3::new(old.x + 5000.0, 0.9, 0.0);
        agents.push(agent(i, i as u32, old, proposed));
        old_positions.push(proposed);
        positions.push(proposed);
    }
    let t = std::time::Instant::now();
    let report = solver.resolve(&physics, &agents, &mut positions);
    assert!(t.elapsed().as_secs_f64() < 2.0);
    assert_eq!(report.budget_rejected, 1, "over the long-move budget");
    assert_eq!(report.long_moves, n as u64);
    assert_eq!(report.candidates, 0, "no pair tested after refusal");
    assert_eq!(positions, old_positions, "positions stay untouched");
}

#[test]
fn w2_short_moves_stay_on_the_grid_path() {
    let physics = flat_world(60.0);
    let mut solver = AgentContacts::new();
    // Normal 5 cm step: grid path, no fallback, no rejection, no invalid.
    let old_a = Vec3::new(0.0, 0.9, 0.0);
    let new_a = Vec3::new(0.05, 0.9, 0.0);
    let b = Vec3::new(0.5, 0.9, 0.0);
    let agents = [agent(0, 0, old_a, new_a), agent(1, 1, b, b)];
    let mut positions = [new_a, b];
    let report = solver.resolve(&physics, &agents, &mut positions);
    assert_eq!(report.long_moves, 0);
    assert_eq!(report.budget_rejected, 0);
    assert_eq!(report.invalid_inputs, 0);
    assert_eq!(report.candidates, 1);
    let _ = AGENT_HALF_HEIGHT + AGENT_RADIUS; // constants kept in scope for clarity
}
