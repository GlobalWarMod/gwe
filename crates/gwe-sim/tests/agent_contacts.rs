//! Plan 55 N3: inter-character capsule contact resolution for `ControllerMode::Fast`.
//!
//! Every scenario drives the real Rapier `Fast` controller through
//! `move_characters_batch` on a synthetic world (flat floor, walls, a doorway, a
//! slab) and feeds the outcomes through [`AgentContacts::resolve`] exactly like
//! `WorldSim::tick` does.

use std::time::Instant;

use gwe_physics::{
    BodyDesc, CharacterControllerDesc, CharacterId, CharacterMoveRequest, ColliderShape,
    ControllerMode, PhysicsWorld, Vec3,
};
use gwe_physics_rapier::RapierPhysicsWorld;
use gwe_sim::agent_contacts::{
    capsule_distance, AgentContacts, ContactAgent, ContactReport, AGENT_HALF_HEIGHT, AGENT_RADIUS,
    MIN_SEPARATION, RESIDUAL_EPS,
};

const DT: f32 = 1.0 / 60.0;
/// Radius sum of two human capsules without the controller skin.
const RADIUS_SUM: f32 = 2.0 * AGENT_RADIUS;

fn add_ground(world: &mut RapierPhysicsWorld) {
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(60.0, 0.5, 60.0))
                .at(Vec3::new(0.0, -0.5, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
}

fn add_box(world: &mut RapierPhysicsWorld, center: Vec3, half: Vec3) {
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(half.x, half.y, half.z))
                .at(center)
                .with_material(0.9, 0.0),
        )
        .unwrap();
}

fn fast_desc(position: Vec3) -> CharacterControllerDesc {
    let mut desc = CharacterControllerDesc::human(position).with_mode(ControllerMode::Fast);
    desc.max_step_height = 0.35;
    desc.snap_to_ground = 0.25;
    desc
}

/// A synthetic crowd: one Rapier world, the Fast characters and the contact solver.
struct Crowd {
    world: RapierPhysicsWorld,
    solver: AgentContacts,
    chars: Vec<CharacterId>,
    /// Logical identity `(id, generation)` per character.
    ids: Vec<(u32, u32)>,
}

impl Crowd {
    fn new() -> Self {
        let mut world = RapierPhysicsWorld::new();
        add_ground(&mut world);
        Self {
            world,
            solver: AgentContacts::new(),
            chars: Vec::new(),
            ids: Vec::new(),
        }
    }

    fn add(&mut self, pos: Vec3, id: u32, generation: u32) -> usize {
        let ch = self.world.create_character(&fast_desc(pos)).unwrap();
        self.chars.push(ch);
        self.ids.push((id, generation));
        self.chars.len() - 1
    }

    /// Settles freshly created characters on the ground (10 idle ticks).
    fn settle(&mut self) {
        self.world.step(DT);
        for _ in 0..10 {
            let reqs: Vec<_> = self
                .chars
                .iter()
                .map(|&c| CharacterMoveRequest::new(c, Vec3::ZERO))
                .collect();
            self.world.move_characters_batch(&reqs, DT).unwrap();
            self.world.step(DT);
        }
    }

    /// One tick: batch move, optional contact resolution (as `WorldSim::tick`
    /// does), corrected positions applied with `translate_character`, world step.
    fn tick(&mut self, velocities: &[Vec3], contacts: bool) -> ContactReport {
        let reqs: Vec<_> = self
            .chars
            .iter()
            .zip(velocities)
            .map(|(&c, &v)| CharacterMoveRequest::new(c, v))
            .collect();
        let mut outcomes = self.world.move_characters_batch(&reqs, DT).unwrap();
        let mut report = ContactReport::default();
        if contacts {
            let mut agents = Vec::with_capacity(outcomes.len());
            let mut positions = Vec::with_capacity(outcomes.len());
            for (i, out) in outcomes.iter().enumerate() {
                agents.push(ContactAgent {
                    agent: i,
                    id: self.ids[i].0,
                    generation: self.ids[i].1,
                    character: out.character,
                    old: out.position - out.translation,
                    proposed: out.position,
                });
                positions.push(out.position);
            }
            report = self.solver.resolve(&self.world, &agents, &mut positions);
            for (k, a) in agents.iter().enumerate() {
                let np = positions[k];
                let out = &mut outcomes[a.agent];
                if np.x == out.position.x
                    && np.y == out.position.y
                    && np.z == out.position.z
                {
                    continue;
                }
                out.position = np;
                out.translation = np - a.old;
                out.velocity = out.translation / DT;
                self.world.translate_character(a.character, np).unwrap();
            }
        }
        self.world.step(DT);
        report
    }

    fn pos(&self, i: usize) -> Vec3 {
        self.world.character_position(self.chars[i]).unwrap()
    }

    fn dist(&self, i: usize, j: usize) -> f32 {
        capsule_distance(self.pos(i), self.pos(j))
    }

    fn min_pair_distance(&self) -> f32 {
        let mut d = f32::MAX;
        for i in 0..self.chars.len() {
            for j in i + 1..self.chars.len() {
                d = d.min(self.dist(i, j));
            }
        }
        d
    }

    fn assert_outside_walls(&self, ctx: &str) {
        for i in 0..self.chars.len() {
            let p = self.pos(i);
            assert!(
                !self
                    .world
                    .capsule_blocked(p, AGENT_HALF_HEIGHT, AGENT_RADIUS),
                "{ctx}: agent {i} at {p:?} overlaps static geometry"
            );
        }
    }
}

/// Exact review case: two `r = 0.35` capsules at 0.78 m moving toward each other
/// 0.05 m/tick (3 m/s at 60 Hz). Without contacts the pair ends at 0.68 m (< 0.70);
/// with contacts it keeps >= 0.70 m (target 0.72 m) for all 30 ticks.
#[test]
fn head_on_pair_078_keeps_minimum_separation() {
    // Baseline: the pre-N3 behaviour (no inter-character resolution).
    let mut before = Crowd::new();
    before.add(Vec3::new(0.0, 0.9, 0.0), 1, 1);
    before.add(Vec3::new(0.78, 0.9, 0.0), 2, 1);
    before.settle();
    assert!((before.dist(0, 1) - 0.78).abs() < 1.0e-3);
    before.tick(
        &[Vec3::new(3.0, 0.0, 0.0), Vec3::new(-3.0, 0.0, 0.0)],
        false,
    );
    let baseline = before.dist(0, 1);
    assert!(
        baseline < RADIUS_SUM,
        "baseline must reproduce the review case: {baseline} < 0.70"
    );
    assert!(
        (baseline - 0.68).abs() < 0.01,
        "review arithmetic expects 0.68 m, got {baseline}"
    );

    // With N3 contact resolution.
    let mut crowd = Crowd::new();
    crowd.add(Vec3::new(0.0, 0.9, 0.0), 1, 1);
    crowd.add(Vec3::new(0.78, 0.9, 0.0), 2, 1);
    crowd.settle();
    let vel = [Vec3::new(3.0, 0.0, 0.0), Vec3::new(-3.0, 0.0, 0.0)];
    let mut first = ContactReport::default();
    let mut deepest_below_70 = 0.0f32;
    let mut deepest_residual = 0.0f32;
    let mut min_seen = f32::MAX;
    for tick in 0..30 {
        let rep = crowd.tick(&vel, true);
        if tick == 0 {
            first = rep;
        }
        let d = crowd.dist(0, 1);
        min_seen = min_seen.min(d);
        assert!(
            d >= RADIUS_SUM - 1.0e-3,
            "tick {tick}: centre distance {d} below 0.70 m"
        );
        assert!(
            d >= MIN_SEPARATION - 2.0e-3,
            "tick {tick}: centre distance {d} below the {MIN_SEPARATION} m target"
        );
        deepest_below_70 = deepest_below_70.max((RADIUS_SUM - d).max(0.0));
        deepest_residual = deepest_residual.max(rep.max_pen_after);
        assert!(
            rep.residual_pairs == 0,
            "tick {tick}: residual pairs {}",
            rep.residual_pairs
        );
    }
    let final_dist = crowd.dist(0, 1);
    assert!(deepest_below_70 <= 1.0e-3, "penetration {deepest_below_70}");
    assert!(deepest_residual <= 1.0e-3);
    assert!(first.colliding >= 1, "pair must be detected as colliding");
    assert!(first.corrections >= 1, "a correction must be applied");
    assert!(
        first.max_pen_before >= 0.035,
        "first tick pre-correction penetration {} (expected ~0.04)",
        first.max_pen_before
    );
    crowd.assert_outside_walls("head-on");
    println!(
        "head-on: baseline {baseline:.4} m -> final {final_dist:.4} m (min {min_seen:.4} m, first pen before {:.4} after {:.4})",
        first.max_pen_before, first.max_pen_after
    );
}

/// High-speed head-on exchange: each capsule moves 0.5 m per tick (30 m/s at
/// 60 Hz) so the proposals swap sides. Without contacts they pass through each
/// other; with contacts both stop at the contact time and never swap.
#[test]
fn head_on_high_speed_exchange_does_not_pass_through() {
    let vel = [Vec3::new(30.0, 0.0, 0.0), Vec3::new(-30.0, 0.0, 0.0)];

    let mut before = Crowd::new();
    before.add(Vec3::new(0.0, 0.9, 0.0), 1, 1);
    before.add(Vec3::new(0.8, 0.9, 0.0), 2, 1);
    before.settle();
    before.tick(&vel, false);
    let (b0, b1) = (before.pos(0), before.pos(1));
    assert!(
        b0.x > b1.x,
        "baseline must swap sides: {} vs {}",
        b0.x,
        b1.x
    );

    let mut crowd = Crowd::new();
    crowd.add(Vec3::new(0.0, 0.9, 0.0), 1, 1);
    crowd.add(Vec3::new(0.8, 0.9, 0.0), 2, 1);
    crowd.settle();
    let report = crowd.tick(&vel, true);
    let (a0, a1) = (crowd.pos(0), crowd.pos(1));
    assert!(
        a0.x < a1.x,
        "capsules must not pass through each other: {} vs {}",
        a0.x,
        a1.x
    );
    let d = crowd.dist(0, 1);
    assert!(
        d >= MIN_SEPARATION - 1.0e-3,
        "stopped at contact: distance {d} < {MIN_SEPARATION}"
    );
    assert_eq!(report.crossing, 1, "crossing counter");
    assert!(report.max_pen_before >= 0.7, "swept penetration before");
    assert!(report.max_pen_after <= 1.0e-3, "residual {}", report.max_pen_after);
    assert_eq!(report.residual_pairs, 0);
    println!(
        "exchange: baseline x={:.3}/{:.3} -> stopped x={:.3}/{:.3} gap {d:.4} (crossing {})",
        b0.x, b1.x, a0.x, a1.x, report.crossing
    );
}

/// Four agents streaming through a 0.9 m doorway in file: the leader is slower
/// so the followers catch up and are held at the contact distance by the
/// resolution; order is preserved, everyone passes and the wait is bounded.
#[test]
fn doorway_stream_four_agents_order_preserved() {
    let mut crowd = Crowd::new();
    // Wall along X at x = 5 with a 0.9 m opening (z in [-0.45, 0.45]).
    add_box(
        &mut crowd.world,
        Vec3::new(5.0, 1.5, -4.225),
        Vec3::new(0.2, 1.5, 3.775),
    );
    add_box(
        &mut crowd.world,
        Vec3::new(5.0, 1.5, 4.225),
        Vec3::new(0.2, 1.5, 3.775),
    );
    for i in 0..4u32 {
        let x = 0.2 + 0.9 * i as f32;
        crowd.add(Vec3::new(x, 0.9, 0.0), i + 1, 1);
    }
    crowd.settle();
    // Front agent (index 3) walks slower: followers catch up and queue behind it.
    let vel = [
        Vec3::new(3.5, 0.0, 0.0),
        Vec3::new(3.5, 0.0, 0.0),
        Vec3::new(3.5, 0.0, 0.0),
        Vec3::new(3.0, 0.0, 0.0),
    ];
    let mut crossed = [None::<usize>; 4];
    let mut total_residual = 0u64;
    let mut min_gap = f32::MAX;
    for tick in 0..150 {
        let rep = crowd.tick(&vel, true);
        total_residual += rep.residual_pairs;
        let p: Vec<Vec3> = (0..4).map(|i| crowd.pos(i)).collect();
        for i in 0..4 {
            assert!(
                (p[i].y - 0.9).abs() < 0.05,
                "tick {tick}: agent {i} left the floor: y={}",
                p[i].y
            );
            if crossed[i].is_none() && p[i].x > 5.5 {
                crossed[i] = Some(tick);
            }
        }
        // Order preserved: agent 3 (front) > agent 2 > agent 1 > agent 0.
        for i in 0..3 {
            assert!(
                p[i + 1].x > p[i].x + 1.0e-3,
                "tick {tick}: order changed: x{}={} x{}={}",
                i,
                p[i].x,
                i + 1,
                p[i + 1].x
            );
        }
        let gap = crowd.min_pair_distance();
        min_gap = min_gap.min(gap);
        assert!(
            gap >= MIN_SEPARATION - 2.0e-3,
            "tick {tick}: gap {gap} below {MIN_SEPARATION}"
        );
    }
    for (i, c) in crossed.iter().enumerate() {
        assert!(
            c.is_some(),
            "agent {i} did not pass the doorway within the bounded wait (x={})",
            crowd.pos(i).x
        );
    }
    assert_eq!(total_residual, 0, "doorway stream must not leave residual overlaps");
    crowd.assert_outside_walls("doorway");
    println!(
        "doorway: passed at ticks {crossed:?}, min gap {min_gap:.4} m, final x {:.2}/{:.2}/{:.2}/{:.2}",
        crowd.pos(0).x,
        crowd.pos(1).x,
        crowd.pos(2).x,
        crowd.pos(3).x
    );
}

/// A stationary queue in front of a wall: a mover walking into the queue must
/// stop at the contact distance and never push a standing agent into the wall.
#[test]
fn stationary_queue_near_wall_not_pushed_into_wall() {
    let mut crowd = Crowd::new();
    // Wall occupying x in [-1, 0].
    add_box(
        &mut crowd.world,
        Vec3::new(-0.5, 2.0, 0.0),
        Vec3::new(0.5, 2.0, 8.0),
    );
    let queue = [0.40f32, 1.15, 1.90];
    for (i, &x) in queue.iter().enumerate() {
        crowd.add(Vec3::new(x, 0.9, 0.0), i as u32 + 1, 1);
    }
    crowd.add(Vec3::new(2.65, 0.9, 0.0), 4, 1);
    crowd.settle();
    let standing: Vec<Vec3> = (0..3).map(|i| crowd.pos(i)).collect();
    let vel = [
        Vec3::ZERO,
        Vec3::ZERO,
        Vec3::ZERO,
        Vec3::new(-3.5, 0.0, 0.0),
    ];
    let mut min_mover_x = f32::MAX;
    for tick in 0..60 {
        let _ = crowd.tick(&vel, true);
        for i in 0..3 {
            let p = crowd.pos(i);
            assert!(
                (p.x - standing[i].x).abs() < 1.0e-4
                    && (p.z - standing[i].z).abs() < 1.0e-4,
                "tick {tick}: stationary agent {i} moved {p:?} from {:?}",
                standing[i]
            );
        }
        let mover = crowd.pos(3);
        min_mover_x = min_mover_x.min(mover.x);
        assert!(
            mover.x >= 1.90 + MIN_SEPARATION - 2.0e-3,
            "tick {tick}: mover at x={} closed on the queue (min {})",
            mover.x,
            1.90 + MIN_SEPARATION
        );
        assert!(mover.x > 0.35, "mover must never reach the wall");
        crowd.assert_outside_walls("queue");
    }
    println!(
        "queue: mover stopped at x={:.4} (queue front x=0.40, wall face x=0)",
        min_mover_x
    );
}

/// Tight corner with a pre-existing overlap: the side next to the wall cannot be
/// pushed further back (its correction would enter the wall), so the wall check
/// rejects it and the remaining separation is shifted to the other side; whatever
/// still does not fit in the per-agent budget is reported as residual penetration
/// instead of being hidden.
#[test]
fn tight_corner_rejects_wall_blocked_correction() {
    let mut crowd = Crowd::new();
    // Walls at x = 0 and z = 0: the valid area starts at x, z >= 0.35.
    add_box(
        &mut crowd.world,
        Vec3::new(-0.5, 2.0, 0.0),
        Vec3::new(0.5, 2.0, 8.0),
    );
    add_box(
        &mut crowd.world,
        Vec3::new(0.0, 2.0, -0.5),
        Vec3::new(8.0, 2.0, 0.5),
    );
    // `a` sits 0.03 m off the wall and overlaps `b` (0.37 m apart, 0.35 m overlap);
    // they creep toward each other 0.02 m per tick.
    crowd.add(Vec3::new(0.38, 0.9, 0.5), 5, 1);
    crowd.add(Vec3::new(0.75, 0.9, 0.5), 1, 1);
    crowd.settle();
    let vel = [Vec3::new(1.2, 0.0, 0.0), Vec3::new(-1.2, 0.0, 0.0)];
    let rep = crowd.tick(&vel, true);
    let (a, b) = (crowd.pos(0), crowd.pos(1));
    let d = crowd.dist(0, 1);
    assert!(
        rep.wall_rejected >= 1,
        "the wall-blocked shift must be rejected (wall_rejected {})",
        rep.wall_rejected
    );
    assert_eq!(
        rep.residual_pairs, 0,
        "the other side must take over the rejected separation"
    );
    assert!(rep.max_pen_after <= 1.0e-3, "residual {}", rep.max_pen_after);
    assert!(
        a.x >= 0.37,
        "the side next to the wall keeps a wall-valid position: x={}",
        a.x
    );
    assert!(
        b.x > 1.0,
        "the other side took over the separation: x={}",
        b.x
    );
    assert!(
        d >= MIN_SEPARATION - 2.0e-3,
        "corner pair resolved to {d} (< {MIN_SEPARATION})"
    );
    crowd.assert_outside_walls("corner");
    println!(
        "corner: a=({:.3},{:.3}) b=({:.3},{:.3}) gap {d:.4}, residual {:.4}, wall_rejected {} wall_checks {}",
        a.x, a.z, b.x, b.z, rep.max_pen_after, rep.wall_rejected, rep.wall_checks
    );
}

/// Narrow channel (`x` in `[0, 0.75]`): a capsule fits with its skin, two cannot
/// pass or be pushed apart along `x`, and both wall directions are blocked. The
/// correction is rejected by the walls and the remaining penetration is exposed
/// as a residual pair instead of hiding or teleporting through a wall.
#[test]
fn narrow_gap_reports_residual_penetration() {
    let mut crowd = Crowd::new();
    add_box(
        &mut crowd.world,
        Vec3::new(-0.5, 2.0, 0.0),
        Vec3::new(0.5, 2.0, 8.0),
    );
    add_box(
        &mut crowd.world,
        Vec3::new(1.25, 2.0, 0.0),
        Vec3::new(0.5, 2.0, 8.0),
    );
    // Overlapping pair in the channel: `a` creeps +0.01 m into the stationary `b`.
    crowd.add(Vec3::new(0.36, 0.9, 0.5), 1, 1);
    crowd.add(Vec3::new(0.38, 0.9, 0.5), 2, 1);
    crowd.settle();
    let vel = [Vec3::new(0.6, 0.0, 0.0), Vec3::ZERO];
    let rep = crowd.tick(&vel, true);
    let (a, b) = (crowd.pos(0), crowd.pos(1));
    let d = crowd.dist(0, 1);
    assert!(rep.colliding >= 1, "the pair must be detected");
    assert!(
        rep.wall_rejected >= 1,
        "both wall-blocked attempts must be rejected (wall_rejected {})",
        rep.wall_rejected
    );
    assert_eq!(
        rep.residual_pairs, 1,
        "the unresolved overlap must be reported as a residual pair"
    );
    assert!(
        rep.max_pen_after > 0.5,
        "residual penetration must be exposed: {}",
        rep.max_pen_after
    );
    assert!(
        d < MIN_SEPARATION - 0.5,
        "the channel cannot separate them: {d}"
    );
    crowd.assert_outside_walls("narrow gap");
    println!(
        "narrow gap: a=({:.3},{:.3}) b=({:.3},{:.3}) gap {d:.4}, residual {:.4}, wall_rejected {}",
        a.x, a.z, b.x, b.z, rep.max_pen_after, rep.wall_rejected
    );
}

/// Two agents created at the same centre and walking the same way: the pair is
/// split along a direction derived from the identity pair, so the result is
/// deterministic, order independent and independent of the thread count.
#[test]
fn coincident_start_is_deterministic() {
    // Direct solver determinism over input permutations and thread counts.
    let world = RapierPhysicsWorld::new();
    let base = [
        ContactAgent {
            agent: 0,
            id: 3,
            generation: 1,
            character: CharacterId(0),
            old: Vec3::new(0.0, 0.9, 0.0),
            proposed: Vec3::new(0.05, 0.9, 0.0),
        },
        ContactAgent {
            agent: 1,
            id: 7,
            generation: 1,
            character: CharacterId(1),
            old: Vec3::new(0.05, 0.9, 0.0),
            proposed: Vec3::new(0.10, 0.9, 0.0),
        },
        ContactAgent {
            agent: 2,
            id: 11,
            generation: 2,
            character: CharacterId(2),
            old: Vec3::new(0.03, 0.9, 0.02),
            proposed: Vec3::new(0.08, 0.9, 0.03),
        },
    ];
    let run = |threads: usize, perm: [usize; 3]| -> Vec<(u32, u32, Vec3)> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        pool.install(|| {
            let agents: Vec<ContactAgent> = perm.iter().map(|&k| base[k]).collect();
            let mut positions: Vec<Vec3> = agents.iter().map(|a| a.proposed).collect();
            let mut solver = AgentContacts::new();
            let report = solver.resolve(&world, &agents, &mut positions);
            assert!(report.colliding >= 1);
            let mut out: Vec<(u32, u32, Vec3)> = agents
                .iter()
                .zip(&positions)
                .map(|(a, &p)| (a.id, a.generation, p))
                .collect();
            out.sort_by_key(|&(id, gen, _)| (id, gen));
            out
        })
    };
    let reference = run(1, [0, 1, 2]);
    for (threads, perm) in [(1, [2, 0, 1]), (4, [0, 1, 2]), (4, [2, 1, 0])] {
        let other = run(threads, perm);
        for (a, b) in reference.iter().zip(&other) {
            assert_eq!((a.0, a.1), (b.0, b.1));
            assert_eq!(
                (a.2.x.to_bits(), a.2.y.to_bits(), a.2.z.to_bits()),
                (b.2.x.to_bits(), b.2.y.to_bits(), b.2.z.to_bits()),
                "threads {threads} perm {perm:?}: {:?} vs {:?}",
                a.2,
                b.2
            );
        }
    }

    // Full Fast-crowd run on two threads: bit-identical outcomes for the pair.
    fn coincident_run(threads: usize, reverse_creation: bool) -> Vec<(u32, Vec3)> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        pool.install(|| {
            let mut crowd = Crowd::new();
            let ids = if reverse_creation { [7u32, 3] } else { [3, 7] };
            for &id in &ids {
                crowd.add(Vec3::new(5.0, 0.9, 5.0), id, 1);
            }
            crowd.settle();
            let vel = [Vec3::new(3.0, 0.0, 0.0), Vec3::new(3.0, 0.0, 0.0)];
            let mut last = ContactReport::default();
            for _ in 0..10 {
                last = crowd.tick(&vel, true);
            }
            assert_eq!(last.residual_pairs, 0);
            let mut out: Vec<(u32, Vec3)> = (0..2)
                .map(|i| (crowd.ids[i].0, crowd.pos(i)))
                .collect();
            out.sort_by_key(|&(id, _)| id);
            out
        })
    }
    let a = coincident_run(1, false);
    let b = coincident_run(4, true);
    for (x, y) in a.iter().zip(&b) {
        assert_eq!(x.0, y.0);
        assert!(
            (x.1.x - y.1.x).abs() < 1.0e-6
                && (x.1.y - y.1.y).abs() < 1.0e-6
                && (x.1.z - y.1.z).abs() < 1.0e-6,
            "threads/order changed the outcome: {:?} vs {:?}",
            x.1,
            y.1
        );
    }
    let d = capsule_distance(a[0].1, a[1].1);
    assert!(
        d >= MIN_SEPARATION - 2.0e-3,
        "coincident pair must be separated: {d}"
    );
    println!(
        "coincident: gap {d:.4} m, positions {:?} / {:?}",
        a[0].1, a[1].1
    );
}

/// Same XZ on two different floors: capsules never interact and walk through
/// each other's floor projection.
#[test]
fn different_floors_same_xz_do_not_interact() {
    let mut crowd = Crowd::new();
    // Thin slab with its top at y = 3.1 (lower capsule top is at 1.8).
    add_box(
        &mut crowd.world,
        Vec3::new(10.0, 3.0, 10.0),
        Vec3::new(6.0, 0.1, 6.0),
    );
    crowd.add(Vec3::new(8.0, 0.9, 10.0), 1, 1);
    crowd.add(Vec3::new(12.0, 4.0, 10.0), 2, 1);
    crowd.settle();
    assert!((crowd.pos(0).y - 0.9).abs() < 0.05, "lower floor y={}", crowd.pos(0).y);
    assert!((crowd.pos(1).y - 4.0).abs() < 0.05, "upper floor y={}", crowd.pos(1).y);
    let vel = [Vec3::new(3.0, 0.0, 0.0), Vec3::new(-3.0, 0.0, 0.0)];
    let mut total_colliding = 0u64;
    let mut total_corrections = 0u64;
    for _ in 0..60 {
        let rep = crowd.tick(&vel, true);
        total_colliding += rep.colliding;
        total_corrections += rep.corrections;
        assert_eq!(rep.colliding, 0, "different floors must never collide");
        assert_eq!(rep.corrections, 0);
    }
    let lower = crowd.pos(0);
    let upper = crowd.pos(1);
    assert!(lower.x > 10.5, "lower agent crossed: x={}", lower.x);
    assert!(upper.x < 9.5, "upper agent crossed: x={}", upper.x);
    println!(
        "floors: lower ends x={:.2} (y={:.2}), upper ends x={:.2} (y={:.2}), colliding {total_colliding} corrections {total_corrections}",
        lower.x, lower.y, upper.x, upper.y
    );
}

/// Performance guard: 10 000 agents on a 1.05 m grid. An idle tick returns
/// before building the grid (zero candidates); a 50 % moving crowd tests local
/// candidate pairs only — far fewer than `N^2 / 2`.
#[test]
fn grid_candidates_scale_for_10k_agents() {
    let world = RapierPhysicsWorld::new();
    let n = 10_000usize;
    let cols = 100usize;
    let spacing = 1.05f32;
    let mut agents = Vec::with_capacity(n);
    let mut idle_positions = Vec::with_capacity(n);
    let mut moving_agents = Vec::with_capacity(n);
    let mut moving_positions = Vec::with_capacity(n);
    for i in 0..n {
        let x = (i % cols) as f32 * spacing;
        let z = (i / cols) as f32 * spacing;
        let p = Vec3::new(x, 0.9, z);
        agents.push(ContactAgent {
            agent: i,
            id: i as u32 + 1,
            generation: 1,
            character: CharacterId(i as u32),
            old: p,
            proposed: p,
        });
        idle_positions.push(p);
        // Half the crowd (even indices) moves 0.05 m along +X; the rest stands.
        let moved = if i % 2 == 0 {
            Vec3::new(x + 0.05, 0.9, z)
        } else {
            p
        };
        moving_agents.push(ContactAgent {
            agent: i,
            id: i as u32 + 1,
            generation: 1,
            character: CharacterId(i as u32),
            old: p,
            proposed: moved,
        });
        moving_positions.push(moved);
    }

    let mut solver = AgentContacts::new();
    // Warm the reusable scratch with one idle call, then measure the steady state.
    let _ = solver.resolve(&world, &agents, &mut idle_positions);
    let t0 = Instant::now();
    let idle = solver.resolve(&world, &agents, &mut idle_positions);
    let idle_ms = t0.elapsed().as_secs_f64() * 1.0e3;
    assert_eq!(idle.moved, 0, "idle crowd has nothing to resolve");
    assert_eq!(idle.candidates, 0, "idle crowd checks no pairs");
    assert_eq!(idle.colliding, 0);

    // Warm the reusable scratch once, then measure the 50 % moving pass.
    let _ = solver.resolve(&world, &moving_agents, &mut moving_positions);
    moving_positions = moving_agents.iter().map(|a| a.proposed).collect();
    let t1 = Instant::now();
    let moving = solver.resolve(&world, &moving_agents, &mut moving_positions);
    let moving_ms = t1.elapsed().as_secs_f64() * 1.0e3;

    let pairs = n as u64 * (n as u64 - 1) / 2;
    assert_eq!(moving.moved, n as u64 / 2);
    assert_eq!(moving.colliding, 0, "1.05 m grid - 0.10 m travel stays clear");
    assert_eq!(moving.corrections, 0);
    assert!(
        moving.candidates < n as u64 * 20,
        "candidates {} must stay local (<< {} pairs)",
        moving.candidates,
        pairs
    );
    println!(
        "10k grid: idle candidates={} ({idle_ms:.3} ms) | 50% moving candidates={} ({moving_ms:.3} ms; {:.1} candidates/agent vs {:.0} for N^2/2)",
        idle.candidates,
        moving.candidates,
        moving.candidates as f64 / n as f64,
        pairs as f64 / n as f64
    );
}

// ---------------------------------------------------------------------------
// Plan 62 §5 D3: conservative watched pairs, honest residuals, scratch memory.
// ---------------------------------------------------------------------------

/// Flat static floor with its top at `y = 0`, flushed into the broad phase.
fn flat_ground(half_x: f32) -> RapierPhysicsWorld {
    let mut world = RapierPhysicsWorld::new();
    add_ground(&mut world);
    let _ = half_x;
    world.step(DT);
    world
}

fn contact_agent(i: usize, id: u32, old: Vec3, proposed: Vec3) -> ContactAgent {
    ContactAgent {
        agent: i,
        id,
        generation: 1,
        character: CharacterId(id),
        old,
        proposed,
    }
}

/// Independent full enumeration over *all* pairs of the final positions: the
/// solver may leave an overlap only if it reports it, and the reported residual
/// counters must match the enumeration exactly (plan 62 §5 D3).
fn assert_residuals_match_full_enumeration(
    ctx: &str,
    positions: &[Vec3],
    report: &ContactReport,
) {
    let mut residual_pairs = 0u64;
    let mut max_pen = 0.0f32;
    let mut worst = (0usize, 0usize, 0.0f32);
    for i in 0..positions.len() {
        for j in i + 1..positions.len() {
            let dist = capsule_distance(positions[i], positions[j]);
            if dist < MIN_SEPARATION {
                let pen = MIN_SEPARATION - dist;
                if pen > max_pen {
                    max_pen = pen;
                    worst = (i, j, dist);
                }
                if pen > RESIDUAL_EPS {
                    residual_pairs += 1;
                }
            }
        }
    }
    let from_world = format!(
        "full enumeration sees {residual_pairs} residual pair(s), deepest {max_pen:.5} \
         (agents {} and {} at {:.4} m); solver reported {} pair(s), deepest {:.5}",
        worst.0, worst.1, worst.2, report.residual_pairs, report.max_pen_after
    );
    assert_eq!(
        residual_pairs, report.residual_pairs,
        "{ctx}: {from_world}"
    );
    assert!(
        (max_pen - report.max_pen_after).abs() <= 1.0e-4,
        "{ctx}: {from_world}"
    );
}

/// The review scenario of plan 62 §5 D3: flat support, equal Y/Z, centres along
/// X at `[-0.20, 0, 1.50, 1.70]` m, the outer agents stand, the inner ones shift
/// by `-0.01` / `+0.01` m. The two inner agents are pushed into each other by
/// the projections against the outer ones (0.52 and 0.98 m); the remaining
/// 0.26 m cannot be removed (both budgets are spent, the outer sides stand), so
/// it must be *detected and reported* instead of silently disappearing.
#[test]
fn review_scene_pinned_inner_pair_reports_honest_residual_026() {
    let world = flat_ground(60.0);
    let agents = [
        contact_agent(0, 0, Vec3::new(-0.20, 0.92, 0.0), Vec3::new(-0.20, 0.92, 0.0)),
        contact_agent(1, 1, Vec3::new(0.0, 0.92, 0.0), Vec3::new(-0.01, 0.92, 0.0)),
        contact_agent(2, 2, Vec3::new(1.50, 0.92, 0.0), Vec3::new(1.51, 0.92, 0.0)),
        contact_agent(3, 3, Vec3::new(1.70, 0.92, 0.0), Vec3::new(1.70, 0.92, 0.0)),
    ];
    let mut positions: Vec<Vec3> = agents.iter().map(|a| a.proposed).collect();
    let mut solver = AgentContacts::new();
    let report = solver.resolve(&world, &agents, &mut positions);

    // Both pre-existing overlaps with the standing outer agents are projected,
    // the standing sides never move.
    assert_eq!(report.colliding, 2, "the two outer overlaps");
    assert_eq!(report.crossing, 0);
    assert_eq!(report.corrections, 2, "one correction per inner agent");
    assert!((positions[0].x + 0.20).abs() < 1.0e-4, "{:?}", positions[0]);
    assert!((positions[3].x - 1.70).abs() < 1.0e-4, "{:?}", positions[3]);
    // The inner agents are pushed to 0.52 and 0.98 m: 0.46 m between them.
    assert!(
        (positions[1].x - 0.52).abs() < 2.0e-3,
        "inner left at {:?}",
        positions[1]
    );
    assert!(
        (positions[2].x - 0.98).abs() < 2.0e-3,
        "inner right at {:?}",
        positions[2]
    );
    let inner_gap = capsule_distance(positions[1], positions[2]);
    assert!(
        (inner_gap - 0.46).abs() < 4.0e-3,
        "inner gap {inner_gap} (expected 0.46)"
    );
    // Honest discovery of the 0.26 m residual: the pair is watched, projected
    // (both budgets are spent so nothing moves) and reported.
    assert_eq!(report.residual_pairs, 1, "the inner pair must be reported");
    assert!(
        (report.max_pen_after - 0.26).abs() < 4.0e-3,
        "reported residual {} (expected 0.26)",
        report.max_pen_after
    );
    assert!(
        report.iterations >= 2,
        "a second pass must look at the pushed pair (iterations {})",
        report.iterations
    );
    assert_residuals_match_full_enumeration("review scene", &positions, &report);
    println!(
        "D3 review: inner at {:.3} / {:.3} m (gap {inner_gap:.3}), residual {:.3} m, iterations {}, corrections {}",
        positions[1].x, positions[2].x, report.max_pen_after, report.iterations, report.corrections
    );
}

/// Two queues, a pass-by, a wall and different floors, each checked against an
/// independent full enumeration of all pairs (plan 62 §5 D3).
#[test]
fn small_scenes_match_independent_full_enumeration() {
    // --- Two parallel queues with two movers pressed into each line ---------
    {
        let world = flat_ground(60.0);
        let mut agents = Vec::new();
        let mut id = 0u32;
        // Queues at z = 0 and z = 1.0 (1.0 m apart: the queues never touch).
        for &z in &[0.0f32, 1.0] {
            for &x in &[0.40f32, 1.15, 1.90] {
                agents.push(contact_agent(
                    agents.len(),
                    id,
                    Vec3::new(x, 0.92, z),
                    Vec3::new(x, 0.92, z),
                ));
                id += 1;
            }
            // Two movers walking into the queue: the first one's proposal
            // already overlaps the back of the queue, the second one's overlaps
            // the first one's proposal (a two-step cascade).
            agents.push(contact_agent(
                agents.len(),
                id,
                Vec3::new(2.62, 0.92, z),
                Vec3::new(2.55, 0.92, z),
            ));
            id += 1;
            agents.push(contact_agent(
                agents.len(),
                id,
                Vec3::new(3.34, 0.92, z),
                Vec3::new(3.25, 0.92, z),
            ));
            id += 1;
        }
        let mut positions: Vec<Vec3> = agents.iter().map(|a| a.proposed).collect();
        let mut solver = AgentContacts::new();
        let report = solver.resolve(&world, &agents, &mut positions);
        assert_eq!(report.budget_rejected, 0);
        assert_eq!(report.colliding, 4, "two overlapping movers per queue");
        // The standing queue members keep their positions.
        for k in 0..agents.len() {
            if k % 5 < 3 {
                assert!(
                    (positions[k].x - agents[k].old.x).abs() < 1.0e-4,
                    "standing queue member {k} moved to {:?}",
                    positions[k]
                );
            }
        }
        // Full separation: the movers stop at the contact distance.
        assert_eq!(report.residual_pairs, 0, "queues must fully separate");
        let mut min_gap = f32::MAX;
        for i in 0..positions.len() {
            for j in i + 1..positions.len() {
                min_gap = min_gap.min(capsule_distance(positions[i], positions[j]));
            }
        }
        assert!(
            min_gap >= MIN_SEPARATION - 2.0e-3,
            "two queues: min gap {min_gap}"
        );
        assert_residuals_match_full_enumeration("two queues", &positions, &report);
        println!(
            "D3 two queues: candidates {}, corrections {}, min gap {min_gap:.4}",
            report.candidates, report.corrections
        );
    }

    // --- Pass-by: two movers crossing with a 0.8 m lateral offset -----------
    {
        let world = flat_ground(60.0);
        let agents = [
            contact_agent(0, 0, Vec3::new(-0.5, 0.92, 0.0), Vec3::new(0.5, 0.92, 0.0)),
            contact_agent(1, 1, Vec3::new(0.5, 0.92, 0.8), Vec3::new(-0.5, 0.92, 0.8)),
        ];
        let mut positions: Vec<Vec3> = agents.iter().map(|a| a.proposed).collect();
        let mut solver = AgentContacts::new();
        let report = solver.resolve(&world, &agents, &mut positions);
        assert_eq!(report.colliding, 0, "0.8 m offset stays clear");
        assert_eq!(report.crossing, 0);
        assert_eq!(report.corrections, 0, "a clear pass-by is not pushed");
        assert_eq!(positions, agents.iter().map(|a| a.proposed).collect::<Vec<_>>());
        assert_eq!(report.residual_pairs, 0);
        assert_residuals_match_full_enumeration("pass-by", &positions, &report);
        println!(
            "D3 pass-by: candidates {}, watched pairs kept the clear outcome",
            report.candidates
        );
    }

    // --- Wall: a mover pinned against a wall, followed by a standing side ---
    {
        let mut world = RapierPhysicsWorld::new();
        add_ground(&mut world);
        // Wall face at x = 0 (occupies x <= 0).
        add_box(
            &mut world,
            Vec3::new(-0.5, 2.0, 0.0),
            Vec3::new(0.5, 2.0, 8.0),
        );
        world.step(DT);
        let agents = [
            contact_agent(0, 0, Vec3::new(0.38, 0.92, 0.5), Vec3::new(0.40, 0.92, 0.5)),
            contact_agent(1, 1, Vec3::new(0.80, 0.92, 0.5), Vec3::new(0.76, 0.92, 0.5)),
            contact_agent(2, 2, Vec3::new(1.20, 0.92, 0.5), Vec3::new(1.20, 0.92, 0.5)),
        ];
        let mut positions: Vec<Vec3> = agents.iter().map(|a| a.proposed).collect();
        let mut solver = AgentContacts::new();
        let report = solver.resolve(&world, &agents, &mut positions);
        assert_eq!(report.budget_rejected, 0);
        assert!(
            report.wall_rejected >= 1,
            "pushing the wall-side agent must be rejected (wall_rejected {})",
            report.wall_rejected
        );
        for (k, p) in positions.iter().enumerate() {
            assert!(
                !world.capsule_blocked(*p, AGENT_HALF_HEIGHT, AGENT_RADIUS),
                "agent {k} ended inside static geometry at {p:?}"
            );
        }
        // The standing side is not moved and the wall side keeps a wall-valid
        // position; whatever does not fit is reported, not hidden.
        assert!((positions[2].x - 1.20).abs() < 1.0e-4, "{:?}", positions[2]);
        assert!(positions[0].x >= 0.35 - 1.0e-4, "{:?}", positions[0]);
        assert_residuals_match_full_enumeration("wall", &positions, &report);
        println!(
            "D3 wall: a={:.3} b={:.3} c={:.3}, wall_rejected {}, residual {:.3} ({} pair(s))",
            positions[0].x,
            positions[1].x,
            positions[2].x,
            report.wall_rejected,
            report.max_pen_after,
            report.residual_pairs
        );
    }

    // --- Different floors: same XZ, a slab in between ------------------------
    {
        let mut world = RapierPhysicsWorld::new();
        add_ground(&mut world);
        // Slab with its top at y = 3.1.
        add_box(
            &mut world,
            Vec3::new(0.0, 3.0, 0.0),
            Vec3::new(6.0, 0.1, 6.0),
        );
        world.step(DT);
        let agents = [
            contact_agent(0, 0, Vec3::new(-0.5, 0.92, 0.0), Vec3::new(0.5, 0.92, 0.0)),
            contact_agent(1, 1, Vec3::new(0.5, 4.02, 0.0), Vec3::new(-0.5, 4.02, 0.0)),
        ];
        let mut positions: Vec<Vec3> = agents.iter().map(|a| a.proposed).collect();
        let mut solver = AgentContacts::new();
        let report = solver.resolve(&world, &agents, &mut positions);
        assert_eq!(report.colliding, 0, "floors are 3.1 m apart");
        assert_eq!(report.crossing, 0);
        assert_eq!(report.corrections, 0);
        assert_eq!(report.residual_pairs, 0);
        assert_eq!(positions, agents.iter().map(|a| a.proposed).collect::<Vec<_>>());
        assert_residuals_match_full_enumeration("different floors", &positions, &report);
        println!("D3 floors: capsule distance stays vertical-only");
    }
}

/// Plan 62 §5 D3 memory: measure the active and retained grid cells, the
/// `watch` length and capacity, the largest watched component and the
/// neighbour distribution on a long level walk and a dense crowd.
#[test]
fn scratch_diagnostics_report_cells_watch_components_and_neighbors() {
    // --- Long corridor walk: 400 agents in a line, all stepping forward ------
    let world = flat_ground(600.0);
    let n = 400usize;
    let spacing = 0.90f32;
    let mut agents = Vec::with_capacity(n);
    for i in 0..n {
        let x = i as f32 * spacing;
        let old = Vec3::new(x, 0.92, 0.0);
        agents.push(contact_agent(i, i as u32, old, Vec3::new(x + 0.03, 0.92, 0.0)));
    }
    let mut positions: Vec<Vec3> = agents.iter().map(|a| a.proposed).collect();
    let mut solver = AgentContacts::new();
    let started = Instant::now();
    let corridor = solver.resolve(&world, &agents, &mut positions);
    let corridor_ms = started.elapsed().as_secs_f64() * 1.0e3;
    let stats = solver.scratch_stats();
    assert_eq!(report_sum(&stats), n, "histogram covers every agent");
    assert_eq!(
        report_degree_sum(&stats),
        2 * stats.watch_len,
        "every watched pair contributes two neighbour degrees"
    );
    assert!(
        stats.watch_capacity >= stats.watch_len,
        "capacity {} < len {}",
        stats.watch_capacity,
        stats.watch_len
    );
    assert!(stats.active_cells <= stats.stored_cells);
    assert!(stats.max_component <= n);
    assert!(stats.max_neighbors < n);
    // A line of 0.90 m spacing links the whole corridor into one component.
    assert_eq!(stats.max_component, n, "the corridor is one watched chain");
    assert_eq!(corridor.residual_pairs, 0);
    println!(
        "D3 corridor (n={n}, {} ms): candidates {} | cells active {} stored {} bucket_capacity {} \
         | watch len {} cap {} | max component {} | max neighbors {} | histogram {:?}",
        format_args!("{corridor_ms:.3}"),
        corridor.candidates,
        stats.active_cells,
        stats.stored_cells,
        stats.bucket_capacity,
        stats.watch_len,
        stats.watch_capacity,
        stats.max_component,
        stats.max_neighbors,
        stats.neighbor_histogram
    );

    // --- Dense crowd: 30 x 30 agents on a 0.80 m lattice, half of them move --
    let side = 30usize;
    let crowd_n = side * side;
    let mut crowd = Vec::with_capacity(crowd_n);
    for i in 0..crowd_n {
        let x = (i % side) as f32 * 0.80;
        let z = (i / side) as f32 * 0.80;
        let old = Vec3::new(x, 0.92, z);
        let moved = if i % 2 == 0 {
            Vec3::new(x + 0.02, 0.92, z)
        } else {
            old
        };
        crowd.push(contact_agent(i, i as u32, old, moved));
    }
    let mut crowd_positions: Vec<Vec3> = crowd.iter().map(|a| a.proposed).collect();
    let mut crowd_solver = AgentContacts::new();
    let started = Instant::now();
    let crowd_report = crowd_solver.resolve(&world, &crowd, &mut crowd_positions);
    let crowd_ms = started.elapsed().as_secs_f64() * 1.0e3;
    let crowd_stats = crowd_solver.scratch_stats();
    assert_eq!(report_sum(&crowd_stats), crowd_n);
    assert_eq!(report_degree_sum(&crowd_stats), 2 * crowd_stats.watch_len);
    assert_eq!(crowd_report.colliding, 0, "0.80 m lattice stays clear");
    assert_eq!(crowd_report.corrections, 0);
    assert_eq!(crowd_report.residual_pairs, 0);
    assert!(
        crowd_stats.watch_len < crowd_n * crowd_n / 4,
        "watch {} must stay local",
        crowd_stats.watch_len
    );
    println!(
        "D3 crowd (n={crowd_n}, {} ms): candidates {} | cells active {} stored {} bucket_capacity {} \
         | watch len {} cap {} | max component {} | max neighbors {} | histogram {:?}",
        format_args!("{crowd_ms:.3}"),
        crowd_report.candidates,
        crowd_stats.active_cells,
        crowd_stats.stored_cells,
        crowd_stats.bucket_capacity,
        crowd_stats.watch_len,
        crowd_stats.watch_capacity,
        crowd_stats.max_component,
        crowd_stats.max_neighbors,
        crowd_stats.neighbor_histogram
    );

    // --- Retention: moving the crowd far away adds cells to the map ---------
    let shift = 500.0f32;
    let mut far = Vec::with_capacity(crowd_n);
    for (i, agent) in crowd.iter().enumerate() {
        let old = Vec3::new(agent.proposed.x + shift, 0.92, agent.proposed.z + shift);
        let proposed = if i % 2 == 0 {
            Vec3::new(old.x + 0.02, 0.92, old.z)
        } else {
            old
        };
        far.push(contact_agent(i, i as u32, old, proposed));
    }
    let mut far_positions: Vec<Vec3> = far.iter().map(|a| a.proposed).collect();
    let far_report = crowd_solver.resolve(&world, &far, &mut far_positions);
    let far_stats = crowd_solver.scratch_stats();
    // The grid is not translation invariant (cells of 1.5 m), so the same
    // lattice shifted by 500 m may cover a couple of buckets/pairs more or
    // less; it must stay of the same order.
    assert!(
        far_report.candidates.abs_diff(crowd_report.candidates) <= 32,
        "candidates {} vs {}",
        crowd_report.candidates,
        far_report.candidates
    );
    assert!(
        far_stats.active_cells.abs_diff(crowd_stats.active_cells) <= 8,
        "active cells {} vs {}",
        crowd_stats.active_cells,
        far_stats.active_cells
    );
    assert!(
        far_stats.stored_cells >= crowd_stats.stored_cells + crowd_stats.active_cells / 2,
        "visited buckets stay in the map ({} -> {})",
        crowd_stats.stored_cells,
        far_stats.stored_cells
    );
    assert!(
        far_stats.watch_capacity >= crowd_stats.watch_len,
        "watch capacity is reused"
    );
    println!(
        "D3 retention: stored cells {} -> {} (active {}), watch len {} cap {}",
        crowd_stats.stored_cells,
        far_stats.stored_cells,
        far_stats.active_cells,
        far_stats.watch_len,
        far_stats.watch_capacity
    );
}

fn report_sum(stats: &gwe_sim::agent_contacts::ContactScratchStats) -> usize {
    stats.neighbor_histogram.iter().sum()
}

fn report_degree_sum(stats: &gwe_sim::agent_contacts::ContactScratchStats) -> usize {
    stats
        .neighbor_histogram
        .iter()
        .enumerate()
        .map(|(degree, count)| degree * count)
        .sum()
}

/// Plan 63/W2 slow path under D3: an agent whose swept rectangle exceeds the
/// grid cell budget is resolved by the exact pair fallback, which also applies
/// the conservative watch rule — no pair of the slow path is dropped silently.
#[test]
fn long_move_fallback_keeps_the_conservative_watch_without_tail_loss() {
    let mut world = RapierPhysicsWorld::new();
    add_ground(&mut world);
    world.step(DT);
    // The long agent jumps 4 km along Z (its swept rectangle is over
    // `MAX_CELLS_PER_AGENT`) and lands 0.5 m from a standing agent; a second
    // standing agent sits 1.0 m from the landing spot (inside the conservative
    // watch reach of the long agent's budget).
    let agents = [
        contact_agent(
            0,
            0,
            Vec3::new(10.5, 0.92, -4000.0),
            Vec3::new(10.5, 0.92, 0.0),
        ),
        contact_agent(1, 1, Vec3::new(10.0, 0.92, 0.0), Vec3::new(10.0, 0.92, 0.0)),
        contact_agent(2, 2, Vec3::new(11.5, 0.92, 0.0), Vec3::new(11.5, 0.92, 0.0)),
    ];
    let mut positions: Vec<Vec3> = agents.iter().map(|a| a.proposed).collect();
    let mut solver = AgentContacts::new();
    let t = Instant::now();
    let report = solver.resolve(&world, &agents, &mut positions);
    assert!(t.elapsed().as_secs_f64() < 2.0, "long step resolved fast");
    assert_eq!(report.long_moves, 1, "the 4 km step uses the slow path");
    assert_eq!(report.budget_rejected, 0);
    assert_eq!(
        report.candidates, 3,
        "the exact fallback tested every pair of the long agent (2) plus the pair of the two standing agents (1)"
    );
    assert_eq!(report.colliding, 1, "the 0.5 m landing overlaps agent 1");
    assert_eq!(report.residual_pairs, 0, "the overlap is fully resolved");
    for (i, j) in [(0usize, 1usize), (0, 2), (1, 2)] {
        let gap = capsule_distance(positions[i], positions[j]);
        assert!(
            gap >= MIN_SEPARATION - 2.0e-3,
            "pair ({i},{j}) left at {gap} m after the slow path"
        );
    }
    // The standing agents never yield.
    assert!((positions[1].x - 10.0).abs() < 1.0e-4, "{:?}", positions[1]);
    assert!((positions[2].x - 11.5).abs() < 1.0e-4, "{:?}", positions[2]);
    assert!(
        (positions[0].x - 10.72).abs() < 5.0e-3,
        "the long agent is pushed away from agent 1: {:?}",
        positions[0]
    );
    assert_residuals_match_full_enumeration("long fallback", &positions, &report);
    println!(
        "D3 long fallback: long at ({:.3}, {:.3}), candidates {}, corrections {}, residual {}",
        positions[0].x, positions[0].z, report.candidates, report.corrections, report.residual_pairs
    );
}
