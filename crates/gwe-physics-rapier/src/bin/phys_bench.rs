//! Spike S4 benchmark: "200 kinematic capsule characters + static terrain trimesh +
//! 2000 ray casts per step + 20 ragdolls"}, 60 Hz, 300 steps.
//!
//! Usage:
//!   phys_bench [--bodies N] [--rays N] [--steps M] [--ragdolls K] [--warmup W]
//!
//! The scenario is back-end agnostic in spirit; this binary drives the Rapier adapter
//! through the `gwe-physics` contract (plus the Rapier adapter's ragdoll joint extension).

use std::time::Instant;

use gwe_physics::{
    BodyDesc, BodyId, CharacterControllerDesc, ColliderShape, PhysicsWorld, Quat, Vec3,
};
use gwe_physics_rapier::{JointDesc, JointKind, RapierPhysicsWorld};

const DT: f32 = 1.0 / 60.0;
const TERRAIN_HALF: f32 = 100.0;
const TERRAIN_CELLS: usize = 64;

/// Deterministic terrain height (gentle hills, max slope ~10-12 degrees).
fn terrain_height(x: f32, z: f32) -> f32 {
    1.5 * (x * 0.06).sin() * (z * 0.055).cos() + 0.4 * (x * 0.19 + z * 0.13).sin()
}

// Grow in whole cells on both sides to preserve triangle density and alignment.
const CELL: f32 = 2. * TERRAIN_HALF / TERRAIN_CELLS as f32;

fn terrain_cells(cols: usize, rows: usize, dolls: usize) -> usize {
    let patrol = cols.saturating_sub(1) as f32 * 3.5 + 10.;
    let back = rows.saturating_sub(1) as f32 * 6. - 30. + 2.;
    let fall = dolls.saturating_sub(1) as f32 * 2.5 + 6.;
    let half = TERRAIN_HALF.max(patrol).max(back).max(fall);
    assert!(half <= 1024. * CELL, "scenario exceeds the benchmark terrain budget");
    2 * (half / CELL).ceil() as usize
}

fn build_terrain(cells: usize, shape: &mut dyn FnMut(ColliderShape)) {
    let n = cells + 1;
    let step = CELL;
    let half = cells as f32 * step * 0.5;
    let mut verts = Vec::with_capacity(n * n);
    for iz in 0..n {
        for ix in 0..n {
            let x = -half + ix as f32 * step;
            let z = -half + iz as f32 * step;
            verts.push(Vec3::new(x, terrain_height(x, z), z));
        }
    }
    let mut indices = Vec::with_capacity(cells * cells * 2);
    for iz in 0..cells {
        for ix in 0..cells {
            let a = (iz * n + ix) as u32;
            let b = a + 1;
            let c = a + n as u32;
            let d = c + 1;
            indices.push([a, c, b]);
            indices.push([b, c, d]);
        }
    }
    shape(ColliderShape::trimesh(verts, indices));
}

/// Tiny deterministic RNG (xorshift64*), so ray distributions are reproducible.
struct Rng(u64);

impl Rng {
    fn next_u32(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u32
    }
    fn unit(&mut self) -> f32 {
        self.next_u32() as f32 / u32::MAX as f32
    }
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }
}

struct CharacterState {
    id: gwe_physics::CharacterId,
    origin_x: f32,
    dir: f32,
}

/// Spawns a ragdoll (7 bodies, 6 joints) hovering at `origin` and returns its body ids.
fn spawn_ragdoll(world: &mut RapierPhysicsWorld, origin: Vec3) -> Vec<BodyId> {
    let p = origin;
    let off = |dx: f32, dy: f32, dz: f32| Vec3::new(p.x + dx, p.y + dy, p.z + dz);
    let mut spawn = |desc: BodyDesc| world.add_body(&desc).expect("ragdoll body");
    let capsule = |hh: f32, r: f32| ColliderShape::capsule(hh, r);

    let pelvis = spawn(
        BodyDesc::dynamic(ColliderShape::cuboid(0.14, 0.10, 0.10))
            .at(p)
            .with_material(0.9, 0.0),
    );
    let torso = spawn(
        BodyDesc::dynamic(capsule(0.20, 0.14))
            .at(off(0.0, 0.42, 0.0))
            .with_material(0.9, 0.0),
    );
    let head = spawn(
        BodyDesc::dynamic(ColliderShape::sphere(0.11))
            .at(off(0.0, 0.85, 0.0))
            .with_material(0.9, 0.0),
    );
    let arm_l = spawn(
        BodyDesc::dynamic(capsule(0.16, 0.055))
            .at(off(-0.30, 0.52, 0.0))
            .with_material(0.9, 0.0),
    );
    let arm_r = spawn(
        BodyDesc::dynamic(capsule(0.16, 0.055))
            .at(off(0.30, 0.52, 0.0))
            .with_material(0.9, 0.0),
    );
    let leg_l = spawn(
        BodyDesc::dynamic(capsule(0.22, 0.075))
            .at(off(-0.10, -0.42, 0.0))
            .with_material(0.9, 0.0),
    );
    let leg_r = spawn(
        BodyDesc::dynamic(capsule(0.22, 0.075))
            .at(off(0.10, -0.42, 0.0))
            .with_material(0.9, 0.0),
    );

    // Joint anchors are given in each body's local frame.
    let mut joint = |b1: BodyId, b2: BodyId, kind: JointKind| {
        world
            .add_joint(&JointDesc {
                body1: b1,
                body2: b2,
                kind,
            })
            .expect("ragdoll joint");
    };
    // Spine: ball joint between pelvis (top) and torso (bottom).
    joint(
        pelvis,
        torso,
        JointKind::Spherical {
            anchor1: Vec3::new(0.0, 0.16, 0.0),
            anchor2: Vec3::new(0.0, -0.26, 0.0),
        },
    );
    // Neck: torso (top) to head (bottom).
    joint(
        torso,
        head,
        JointKind::Spherical {
            anchor1: Vec3::new(0.0, 0.32, 0.0),
            anchor2: Vec3::new(0.0, -0.11, 0.0),
        },
    );
    // Shoulders.
    joint(
        torso,
        arm_l,
        JointKind::Spherical {
            anchor1: Vec3::new(-0.22, 0.26, 0.0),
            anchor2: Vec3::new(0.08, 0.16, 0.0),
        },
    );
    joint(
        torso,
        arm_r,
        JointKind::Spherical {
            anchor1: Vec3::new(0.22, 0.26, 0.0),
            anchor2: Vec3::new(-0.08, 0.16, 0.0),
        },
    );
    // Hips: hinges around local X with human-like limits.
    joint(
        pelvis,
        leg_l,
        JointKind::Revolute {
            axis: Vec3::X,
            anchor1: Vec3::new(-0.10, -0.10, 0.0),
            anchor2: Vec3::new(0.0, 0.32, 0.0),
            limits: Some([-1.4, 0.4]),
        },
    );
    joint(
        pelvis,
        leg_r,
        JointKind::Revolute {
            axis: Vec3::X,
            anchor1: Vec3::new(0.10, -0.10, 0.0),
            anchor2: Vec3::new(0.0, 0.32, 0.0),
            limits: Some([-1.4, 0.4]),
        },
    );

    vec![pelvis, torso, head, arm_l, arm_r, leg_l, leg_r]
}

struct Stats {
    avg: f64,
    p95: f64,
    max: f64,
    min: f64,
}

fn stats(values: &mut [f64]) -> Stats {
    if values.is_empty() {
        return Stats {
            avg: 0.0,
            p95: 0.0,
            max: 0.0,
            min: 0.0,
        };
    }
    let sum: f64 = values.iter().sum();
    let avg = sum / values.len() as f64;
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let idx = ((values.len() as f64 - 1.0) * 0.95).round() as usize;
    Stats {
        avg,
        p95: values[idx],
        max: *values.last().unwrap(),
        min: values[0],
    }
}

struct Args {
    bodies: usize,
    rays: usize,
    steps: usize,
    ragdolls: usize,
    warmup: usize,
}

impl Args {
    fn parse() -> Result<Self, String> {
        let mut a = Args {
            bodies: 200,
            rays: 2000,
            steps: 300,
            ragdolls: 20,
            warmup: 30,
        };
        let mut it = std::env::args().skip(1);
        while let Some(arg) = it.next() {
            let mut take = |name: &str| -> Result<usize, String> {
                it.next()
                    .ok_or_else(|| format!("missing value for {name}"))?
                    .parse::<usize>()
                    .map_err(|_| format!("invalid value for {name}"))
            };
            match arg.as_str() {
                "--bodies" => a.bodies = take("--bodies")?,
                "--rays" => a.rays = take("--rays")?,
                "--steps" => a.steps = take("--steps")?,
                "--ragdolls" => a.ragdolls = take("--ragdolls")?,
                "--warmup" => a.warmup = take("--warmup")?,
                "-h" | "--help" => {
                    println!("usage: phys_bench [--bodies N] [--rays N] [--steps M] [--ragdolls K] [--warmup W]");
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        if a.bodies == 0 && a.rays == 0 && a.ragdolls == 0 {
            return Err("nothing to simulate".into());
        }
        Ok(a)
    }
}

fn main() {
    let args = match Args::parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };

    let mut world = RapierPhysicsWorld::new();
    let caps = world.capabilities();

    // --- Static terrain trimesh -------------------------------------------------------
    let cols = 20usize.max((args.bodies as f32).sqrt().ceil() as usize * 2);
    let cols = cols.min(args.bodies.max(1));
    let rows = args.bodies.div_ceil(cols);
    let cells = terrain_cells(cols, rows, args.ragdolls);
    let half = cells as f32 * CELL * 0.5;
    let supported = |p: Vec3| p.is_finite() && p.x.abs() < half && p.z.abs() < half && p.y > -3.;
    let mut invalid = 0usize;
    let mut terrain_shape = None;
    build_terrain(cells, &mut |s| terrain_shape = Some(s));
    let terrain = world
        .add_body(&BodyDesc::static_body(terrain_shape.unwrap()).with_material(0.9, 0.0))
        .expect("terrain body");

    // --- 200 capsule characters patrolling waypoints on the terrain --------------------
    let mut characters = Vec::with_capacity(args.bodies);
    for i in 0..args.bodies {
        let cx = i % cols;
        let cz = i / cols;
        let x0 = -((cols as f32 - 1.0) * 0.5) * 7.0 + cx as f32 * 7.0;
        let z0 = 30.0 - cz as f32 * 6.0;
        let y0 = terrain_height(x0, z0) + 0.55 + 0.35 + 0.05;
        assert!(supported(Vec3::new(x0, y0, z0)));
        let mut desc = CharacterControllerDesc::human(Vec3::new(x0, y0, z0));
        desc.max_step_height = 0.35;
        desc.snap_to_ground = 0.25;
        let id = world.create_character(&desc).expect("character");
        characters.push(CharacterState {
            id,
            origin_x: x0,
            dir: if i % 2 == 0 { 1.0 } else { -1.0 },
        });
    }

    // --- 20 ragdolls dropped over the terrain ------------------------------------------
    let mut ragdoll_bodies: Vec<Vec<BodyId>> = Vec::new();
    let mut ragdoll_spawn: Vec<Vec<Vec3>> = Vec::new();
    for r in 0..args.ragdolls {
        let rx = -((args.ragdolls as f32 - 1.0) * 0.5) * 5.0 + r as f32 * 5.0;
        let rz = -20.0 + (r % 4) as f32 * 4.0;
        let origin = Vec3::new(rx, terrain_height(rx, rz) + 3.0 + (r % 3) as f32 * 0.6, rz);
        let bodies = spawn_ragdoll(&mut world, origin);
        let spawn_pos: Vec<Vec3> = bodies
            .iter()
            .map(|id| world.body_transform(*id).unwrap().position)
            .collect();
        assert!(spawn_pos.iter().copied().all(supported));
        // Give each ragdoll a random-ish initial lean, so they don't all fall identically.
        for (b_idx, id) in bodies.iter().enumerate() {
            let lean = 0.15 * (r as f32 * 0.7 + b_idx as f32 * 0.3).sin();
            let rot = Quat::from_rotation_z(lean) * Quat::from_rotation_y(0.4 * r as f32);
            let pos = world.body_transform(*id).unwrap().position;
            world
                .set_body_transform(*id, gwe_physics::Transform::new(pos, rot))
                .unwrap();
        }
        ragdoll_bodies.push(bodies);
        ragdoll_spawn.push(spawn_pos);
    }

    // Fresh RNG after warmup, so the measured ray workload is reproducible run to run.
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15u64);

    // --- Warmup (settles ragdolls & characters onto terrain) ---------------------------
    for _ in 0..args.warmup {
        for ch in &mut characters {
            let vx = ch.dir * 3.5;
            world.move_character(ch.id, Vec3::new(vx, 0.0, 0.0), DT).unwrap();
            let pos = world.character_position(ch.id).expect("live character");
            invalid += usize::from(!supported(pos));
            if (pos.x - ch.origin_x) * ch.dir > 8.0 {
                ch.dir = -ch.dir;
            }
        }
        world.step(DT);
    }

    // Reset RNG so measured ray workload is identical every run.

    let mut total_ms = Vec::with_capacity(args.steps);
    let mut chars_ms = Vec::with_capacity(args.steps);
    let mut step_ms = Vec::with_capacity(args.steps);
    let mut rays_ms = Vec::with_capacity(args.steps);
    let mut ray_hits: u64 = 0;
    let mut heap_lists = 0u64;
    let mut reserved_bytes = 0usize;
    let mut char_collisions: u64 = 0;
    let mut grounded_count: u64 = 0;
    let mut char_samples: u64 = 0;
    let mut char_travel: f32 = 0.0;

    for _step in 0..args.steps {
        let t_frame = Instant::now();

        // 1) Characters: move along their patrol waypoints over the terrain.
        let t0 = Instant::now();
        for ch in &characters {
            let vx = ch.dir * 3.5;
            let res = world
                .move_character(ch.id, Vec3::new(vx, 0.0, 0.0), DT)
                .expect("move_character");
            heap_lists += u64::from(res.collisions.capacity() != 0);
            reserved_bytes += res.collisions.capacity() * std::mem::size_of::<gwe_physics::MoveCollision>();
            char_collisions += res.collisions.len() as u64;
            char_samples += 1;
            char_travel += res.translation.x.abs();
            grounded_count += res.grounded as u64;
        }
        // Flip directions for characters that reached their waypoint.
        for ch in &mut characters {
            if let Some(pos) = world.character_position(ch.id) {
                invalid += usize::from(!supported(pos));
                if (pos.x - ch.origin_x) * ch.dir > 8.0 {
                    ch.dir = -ch.dir;
                }
            }
        }
        chars_ms.push(t0.elapsed().as_secs_f64() * 1e3);

        // 2) Dynamics step (ragdolls, kinematic propagation, broad-phase/narrow-phase).
        let t1 = Instant::now();
        world.step(DT);
        step_ms.push(t1.elapsed().as_secs_f64() * 1e3);

        // 3) 2000 ray casts against the fresh query state.
        let t2 = Instant::now();
        for r in 0..args.rays {
            let result = if r % 10 == 0 && !characters.is_empty() {
                // Aimed shot at a character capsule (vision / hit-scan style).
                let ch = &characters[r % characters.len()];
                let target = world
                    .character_position(ch.id)
                    .unwrap_or(Vec3::new(0.0, 2.0, 0.0))
                    + Vec3::new(0.0, 0.4, 0.0);
                let ox = target.x + rng.range(-20.0, 20.0);
                let oz = target.z + rng.range(-20.0, 20.0);
                let oy = target.y + rng.range(1.0, 10.0);
                let origin = Vec3::new(ox, oy, oz);
                let dir = target - origin;
                world.cast_ray(origin, dir, 80.0)
            } else {
                // Scatter shot down into the terrain.
                let x = rng.range(-TERRAIN_HALF + 5.0, TERRAIN_HALF - 5.0);
                let z = rng.range(-TERRAIN_HALF + 5.0, TERRAIN_HALF - 5.0);
                let y = terrain_height(x, z) + rng.range(6.0, 20.0);
                let dir = Vec3::new(rng.range(-0.6, 0.6), rng.range(-1.0, -0.25), rng.range(-0.6, 0.6));
                world.cast_ray(Vec3::new(x, y, z), dir, 60.0)
            };
            if result.hit {
                ray_hits += 1;
            }
        }
        rays_ms.push(t2.elapsed().as_secs_f64() * 1e3);

        total_ms.push(t_frame.elapsed().as_secs_f64() * 1e3);
    }

    // --- Collect results ---------------------------------------------------------------
    let total = stats(&mut total_ms);
    let chars = stats(&mut chars_ms);
    let step = stats(&mut step_ms);
    let rays = stats(&mut rays_ms);

    let bodies = world.body_count();
    let stats_world = world.stats();
    let os_threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    #[cfg(feature = "parallel")]
    let rayon_threads = rapier3d::rayon::current_num_threads();
    #[cfg(not(feature = "parallel"))]
    let rayon_threads = 1usize;

    let total_ray_count = args.rays as u64 * args.steps as u64;
    let total_ray_ms: f64 = rays_ms.iter().sum();
    let rays_per_sec = if total_ray_ms > 0.0 {
        total_ray_count as f64 / (total_ray_ms / 1e3)
    } else {
        0.0
    };
    let hit_rate = if total_ray_count > 0 {
        ray_hits as f64 / total_ray_count as f64 * 100.0
    } else {
        0.0
    };

    // Ragdoll sanity & settling metrics.
    let mut ragdoll_finite = true;
    let mut ragdoll_min_pair = f32::INFINITY;
    let mut ragdoll_max_pair = 0.0f32;
    let mut ragdoll_avg_drop = 0.0f32;
    let mut ragdoll_bodies_total = 0usize;
    let mut ragdoll_min_y = f32::INFINITY;
    let mut ragdoll_max_y = f32::NEG_INFINITY;
    for (ri, bodies) in ragdoll_bodies.iter().enumerate() {
        let mut pts = Vec::new();
        for (bi, id) in bodies.iter().enumerate() {
            if let Some(t) = world.body_transform(*id) {
                if !t.is_finite() {
                    ragdoll_finite = false;
                }
                invalid += usize::from(!supported(t.position));
                pts.push(t.position);
                ragdoll_avg_drop += ragdoll_spawn[ri][bi].y - t.position.y;
                ragdoll_bodies_total += 1;
                ragdoll_min_y = ragdoll_min_y.min(t.position.y);
                ragdoll_max_y = ragdoll_max_y.max(t.position.y);
            } else {
                ragdoll_finite = false;
            }
        }
        for a in 0..pts.len() {
            for b in (a + 1)..pts.len() {
                let d = pts[a].distance(pts[b]);
                ragdoll_min_pair = ragdoll_min_pair.min(d);
                ragdoll_max_pair = ragdoll_max_pair.max(d);
            }
        }
    }
    if ragdoll_bodies_total > 0 {
        ragdoll_avg_drop /= ragdoll_bodies_total as f32;
    }

    println!("=== GWE physics bench (gwe-physics-rapier) ===");
    println!("backend          : {}", caps.backend);
    println!(
        "capabilities     : parallel={} deterministic={} trimesh={} character_controller={} joints={}",
        caps.parallel, caps.deterministic, caps.trimesh, caps.character_controller, caps.joints
    );
    println!(
        "cpu threads      : os={} rayon_pool={} (parallel feature={})",
        os_threads, rayon_threads, cfg!(feature = "parallel")
    );
    println!(
        "scenario         : characters={} rays/step={} ragdolls={} ({} ragdoll bodies) steps={} dt={:.5}s warmup={}",
        args.bodies,
        args.rays,
        args.ragdolls,
        ragdoll_bodies_total,
        args.steps,
        DT,
        args.warmup
    );
    println!(
        "world stats      : bodies={} colliders={} characters={} steps={} terrain_body={:?}",
        bodies, stats_world.colliders, stats_world.characters, stats_world.steps, terrain
    );
    println!();
    println!("-- per-step timings (ms) --");
    println!(
        "total frame      : avg {:.3}  p95 {:.3}  max {:.3}  min {:.3}",
        total.avg, total.p95, total.max, total.min
    );
    println!(
        "  characters ({:>4}) : avg {:.3}  p95 {:.3}  max {:.3}   => {:.3} ms per 200 characters",
        args.bodies,
        chars.avg,
        chars.p95,
        chars.max,
        if args.bodies > 0 { chars.avg * 200.0 / args.bodies as f64 } else { 0.0 }
    );
    println!(
        "  world.step     : avg {:.3}  p95 {:.3}  max {:.3}",
        step.avg, step.p95, step.max
    );
    println!(
        "  ray casts ({:>4}): avg {:.3}  p95 {:.3}  max {:.3}   => {:.0} rays/sec ({:.2} us/ray)",
        args.rays,
        rays.avg,
        rays.p95,
        rays.max,
        rays_per_sec,
        if total_ray_count > 0 { total_ray_ms * 1e3 / total_ray_count as f64 } else { 0.0 }
    );
    println!();
    println!("-- scenario counters --");
    println!(
        "characters       : grounded={:.1}%  avg travel/step={:.3} m  collisions/step={:.2}  moved={:.2} m/s",
        if char_samples > 0 { grounded_count as f64 / char_samples as f64 * 100.0 } else { 0.0 },
        if char_samples > 0 { char_travel as f64 / char_samples as f64 } else { 0.0 },
        if args.steps > 0 { char_collisions as f64 / args.steps as f64 } else { 0.0 },
        if args.steps > 0 && char_samples > 0 {
            char_travel as f64 / (DT as f64 * char_samples as f64)
        } else { 0.0 }
    );
    println!(
        "ray casts        : hits={} ({:.1}%)",
        ray_hits, hit_rate
    );
    println!(
        "ragdolls         : finite={}  avg drop={:.2} m  final y range=[{:.2}, {:.2}]  pair dist range=[{:.2}, {:.2}] m  joints={}",
        ragdoll_finite,
        ragdoll_avg_drop,
        if ragdoll_min_y.is_finite() { ragdoll_min_y } else { 0.0 },
        if ragdoll_max_y.is_finite() { ragdoll_max_y } else { 0.0 },
        if ragdoll_min_pair.is_finite() { ragdoll_min_pair } else { 0.0 },
        ragdoll_max_pair,
        world.joint_count()
    );
    println!("terrain half={half} cells={cells} invalid={invalid} contact_lists={heap_lists}/{char_samples} capacity_bytes_sum={reserved_bytes}");
    assert!(ragdoll_finite && invalid == 0, "invalid scenario");
}

#[test]
fn terrain_covers_patrol_and_fall_margins() {
    for (columns, rows, dolls) in [(30, 7, 20), (46, 12, 64), (20, 32, 0)] {
        let half = terrain_cells(columns, rows, dolls) as f32 * CELL / 2.;
        assert!(half >= (columns - 1) as f32 * 3.5 + 10.);
        assert!(half >= dolls.saturating_sub(1) as f32 * 2.5 + 6.);
        assert!(half >= (rows - 1) as f32 * 6. - 28.);
    }
}
