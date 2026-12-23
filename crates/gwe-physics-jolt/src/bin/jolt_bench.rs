//! Spike S4 Jolt-side benchmark (subset of the full scenario).
//!
//! Runs the comparable parts of the `phys_bench` scenario on the Jolt adapter:
//!
//! * static terrain trimesh (same 64x64 synthetic terrain as the Rapier bench);
//! * `--bodies` kinematic capsules moved along waypoints (teleport only â€” the Jolt
//!   `CharacterVirtual` controller is NOT wired in this spike, so this is not a KCC);
//! * `--ragdolls` x 7 dynamic capsules/boxes dropped over the terrain **without joints**
//!   (Jolt constraints are not wired in the spike either);
//! * `--rays` ray casts per step against terrain, bodies and kinematic capsules.
//!
//! Output mirrors the Rapier bench so `world.step` and ray-cast numbers are directly
//! comparable; character/ragdoll rows carry the caveats above.
//!
//! Usage: jolt_bench [--bodies N] [--rays N] [--steps M] [--ragdolls K] [--warmup W] [--workers T]

use std::time::Instant;

use gwe_physics::{
    BodyDesc, BodyId, ColliderShape, PhysicsWorld, Quat, Transform, Vec3,
};
use gwe_physics_jolt::JoltPhysicsWorld;

const DT: f32 = 1.0 / 60.0;
const TERRAIN_HALF: f32 = 100.0;
const TERRAIN_CELLS: usize = 64;

fn terrain_height(x: f32, z: f32) -> f32 {
    1.5 * (x * 0.06).sin() * (z * 0.055).cos() + 0.4 * (x * 0.19 + z * 0.13).sin()
}

fn build_terrain() -> ColliderShape {
    let n = TERRAIN_CELLS + 1;
    let step = (2.0 * TERRAIN_HALF) / TERRAIN_CELLS as f32;
    let mut verts = Vec::with_capacity(n * n);
    for iz in 0..n {
        for ix in 0..n {
            let x = -TERRAIN_HALF + ix as f32 * step;
            let z = -TERRAIN_HALF + iz as f32 * step;
            verts.push(Vec3::new(x, terrain_height(x, z), z));
        }
    }
    let mut indices = Vec::with_capacity(TERRAIN_CELLS * TERRAIN_CELLS * 2);
    for iz in 0..TERRAIN_CELLS {
        for ix in 0..TERRAIN_CELLS {
            let a = (iz * n + ix) as u32;
            let b = a + 1;
            let c = a + n as u32;
            let d = c + 1;
            indices.push([a, c, b]);
            indices.push([b, c, d]);
        }
    }
    ColliderShape::trimesh(verts, indices)
}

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

struct CharState {
    id: BodyId,
    origin_x: f32,
    pos: Vec3,
    dir: f32,
}

struct Stats {
    avg: f64,
    p95: f64,
    max: f64,
    min: f64,
}

fn stats(values: &mut [f64]) -> Stats {
    if values.is_empty() {
        return Stats { avg: 0.0, p95: 0.0, max: 0.0, min: 0.0 };
    }
    let avg = values.iter().sum::<f64>() / values.len() as f64;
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
    workers: u32,
}

impl Args {
    fn parse() -> Result<Self, String> {
        let default_workers = std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(1).clamp(1, 16) as u32)
            .unwrap_or(1);
        let mut a = Args {
            bodies: 200,
            rays: 2000,
            steps: 300,
            ragdolls: 20,
            warmup: 30,
            workers: default_workers,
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
                "--workers" => a.workers = take("--workers")? as u32,
                "-h" | "--help" => {
                    println!("usage: jolt_bench [--bodies N] [--rays N] [--steps M] [--ragdolls K] [--warmup W] [--workers T]");
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(a)
    }
}

/// Spawns a 7-body ragdoll-like group (no joints in the Jolt spike subset).
fn spawn_group(world: &mut JoltPhysicsWorld, origin: Vec3, r: usize) -> Vec<BodyId> {
    let off = |dx: f32, dy: f32, dz: f32| Vec3::new(origin.x + dx, origin.y + dy, origin.z + dz);
    let caps = |hh: f32, rad: f32| ColliderShape::capsule(hh, rad);
    let mut out = Vec::new();
    let mut add = |shape: ColliderShape, pos: Vec3| {
        let lean = 0.15 * (r as f32 * 0.7 + pos.y as f32 * 0.3).sin();
        let rot = Quat::from_rotation_z(lean) * Quat::from_rotation_y(0.4 * r as f32);
        let id = world
            .add_body(&BodyDesc::dynamic(shape).at(pos).with_rotation(rot).with_material(0.9, 0.0))
            .expect("jolt body");
        out.push(id);
    };
    add(ColliderShape::cuboid(0.14, 0.10, 0.10), origin);
    add(caps(0.20, 0.14), off(0.0, 0.42, 0.0));
    add(ColliderShape::sphere(0.11), off(0.0, 0.85, 0.0));
    add(caps(0.16, 0.055), off(-0.30, 0.52, 0.0));
    add(caps(0.16, 0.055), off(0.30, 0.52, 0.0));
    add(caps(0.22, 0.075), off(-0.10, -0.42, 0.0));
    add(caps(0.22, 0.075), off(0.10, -0.42, 0.0));
    out
}

fn main() {
    let args = match Args::parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };

    let mut world = JoltPhysicsWorld::with_worker_threads(args.workers).expect("Jolt world");
    let caps = world.capabilities();

    // Static terrain trimesh.
    let terrain = world
        .add_body(&BodyDesc::static_body(build_terrain()).with_material(0.9, 0.0))
        .expect("terrain");

    // Kinematic capsules (teleport-only stand-in for characters; no KCC in the Jolt subset).
    let cols = 20usize.max((args.bodies as f32).sqrt().ceil() as usize * 2);
    let cols = cols.min(args.bodies.max(1));
    let rows = args.bodies.div_ceil(cols);
    let mut characters = Vec::with_capacity(args.bodies);
    for i in 0..args.bodies {
        let cx = i % cols;
        let cz = i / cols;
        let x0 = -((cols as f32 - 1.0) * 0.5) * 7.0 + cx as f32 * 7.0;
        let z0 = -(cz as f32) * 6.0 + 30.0;
        let y0 = terrain_height(x0, z0) + 0.9 + 0.02;
        let pos = Vec3::new(x0, y0, z0);
        let id = world
            .add_body(
                &BodyDesc::kinematic(ColliderShape::capsule(0.55, 0.35))
                    .at(pos)
                    .with_material(0.9, 0.0),
            )
            .expect("kinematic capsule");
        characters.push(CharState {
            id,
            origin_x: x0,
            pos,
            dir: if i % 2 == 0 { 1.0 } else { -1.0 },
        });
    }
    let _ = rows;

    // Dynamic ragdoll-shaped groups without joints.
    let mut groups: Vec<Vec<BodyId>> = Vec::new();
    for r in 0..args.ragdolls {
        let rx = -((args.ragdolls as f32 - 1.0) * 0.5) * 5.0 + r as f32 * 5.0;
        let rz = -20.0 + (r % 4) as f32 * 4.0;
        let origin = Vec3::new(rx, terrain_height(rx, rz) + 3.0 + (r % 3) as f32 * 0.6, rz);
        groups.push(spawn_group(&mut world, origin, r));
    }

    let ray_seed = 0x9E37_79B9_7F4A_7C15u64;

    // Warmup.
    for _ in 0..args.warmup {
        for ch in &mut characters {
            ch.pos.x += ch.dir * 3.5 * DT;
            world
                .set_body_next_kinematic_transform(ch.id, Transform::from_translation(ch.pos))
                .unwrap();
        }
        world.step(DT);
    }

    let mut rng = Rng(ray_seed);
    let mut total_ms = Vec::with_capacity(args.steps);
    let mut chars_ms = Vec::with_capacity(args.steps);
    let mut step_ms = Vec::with_capacity(args.steps);
    let mut rays_ms = Vec::with_capacity(args.steps);
    let mut ray_hits: u64 = 0;
    let mut char_travel = 0.0f64;
    let mut char_samples: u64 = 0;

    for _ in 0..args.steps {
        let t_frame = Instant::now();

        // 1) Move kinematic capsules along their waypoints.
        let t0 = Instant::now();
        for ch in &mut characters {
            ch.pos.x += ch.dir * 3.5 * DT;
            ch.pos.y = terrain_height(ch.pos.x, ch.pos.z) + 0.92;
            world
                .set_body_next_kinematic_transform(ch.id, Transform::from_translation(ch.pos))
                .expect("teleport");
            char_travel += (ch.dir * 3.5 * DT) as f64;
            char_samples += 1;
            if (ch.pos.x - ch.origin_x).abs() > 8.0 {
                ch.dir = -ch.dir;
            }
        }
        chars_ms.push(t0.elapsed().as_secs_f64() * 1e3);

        // 2) Physics step.
        let t1 = Instant::now();
        world.step(DT);
        step_ms.push(t1.elapsed().as_secs_f64() * 1e3);

        // 3) Ray casts (same distribution as the Rapier benchmark).
        let t2 = Instant::now();
        for r in 0..args.rays {
            let result = if r % 10 == 0 && !characters.is_empty() {
                let ch = &characters[r % characters.len()];
                let target = ch.pos + Vec3::new(0.0, 0.4, 0.0);
                let origin = Vec3::new(
                    target.x + rng.range(-20.0, 20.0),
                    target.y + rng.range(1.0, 10.0),
                    target.z + rng.range(-20.0, 20.0),
                );
                world.cast_ray(origin, target - origin, 80.0)
            } else {
                let x = rng.range(-TERRAIN_HALF + 5.0, TERRAIN_HALF - 5.0);
                let z = rng.range(-TERRAIN_HALF + 5.0, TERRAIN_HALF - 5.0);
                let y = terrain_height(x, z) + rng.range(6.0, 20.0);
                let dir = Vec3::new(
                    rng.range(-0.6, 0.6),
                    rng.range(-1.0, -0.25),
                    rng.range(-0.6, 0.6),
                );
                world.cast_ray(Vec3::new(x, y, z), dir, 60.0)
            };
            if result.hit {
                ray_hits += 1;
            }
        }
        rays_ms.push(t2.elapsed().as_secs_f64() * 1e3);

        total_ms.push(t_frame.elapsed().as_secs_f64() * 1e3);
    }

    let total = stats(&mut total_ms);
    let chars = stats(&mut chars_ms);
    let step = stats(&mut step_ms);
    let rays = stats(&mut rays_ms);

    let os_threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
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

    // Dynamic group sanity.
    let mut finite = true;
    let mut total_dyn = 0usize;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut avg_speed = 0.0f32;
    for group in &groups {
        for id in group {
            match (world.body_transform(*id), world.body_velocity(*id)) {
                (Some(t), Some(v)) => {
                    if !t.is_finite() || !v.linear.is_finite() {
                        finite = false;
                    }
                    min_y = min_y.min(t.position.y);
                    max_y = max_y.max(t.position.y);
                    avg_speed += v.linear.length();
                    total_dyn += 1;
                }
                _ => finite = false,
            }
        }
    }
    if total_dyn > 0 {
        avg_speed /= total_dyn as f32;
    }

    println!("=== GWE physics bench (gwe-physics-jolt spike subset) ===");
    println!("backend          : {}", caps.backend);
    println!(
        "capabilities     : parallel={} deterministic={} trimesh={} character_controller={} joints={}",
        caps.parallel, caps.deterministic, caps.trimesh, caps.character_controller, caps.joints
    );
    println!(
        "cpu threads      : os={} jolt_worker_threads={}",
        os_threads,
        world.worker_threads()
    );
    println!(
        "scenario         : kinematic_capsules={} (teleport only, NO character controller) rays/step={} dynamic_groups={} ({} bodies, NO joints) steps={} dt={:.5}s warmup={}",
        args.bodies, args.rays, args.ragdolls, total_dyn, args.steps, DT, args.warmup
    );
    println!(
        "world stats      : bodies={} colliders={} steps={} terrain_body={:?}",
        world.body_count(),
        world.stats().colliders,
        world.stats().steps,
        terrain
    );
    println!();
    println!("-- per-step timings (ms) --");
    println!(
        "total frame      : avg {:.3}  p95 {:.3}  max {:.3}  min {:.3}",
        total.avg, total.p95, total.max, total.min
    );
    println!(
        "  kinematic teleport ({:>4}): avg {:.3}  p95 {:.3}  max {:.3}   => {:.3} ms per 200 capsules (NOT a KCC)",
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
        "kinematic capsules: moved={:.2} m/s  samples={}",
        if char_samples > 0 && args.steps > 0 {
            char_travel / (DT as f64 * char_samples as f64)
        } else {
            0.0
        },
        char_samples
    );
    println!("ray casts        : hits={} ({:.1}%)", ray_hits, hit_rate);
    println!(
        "dynamic groups   : finite={}  bodies={}  final y range=[{:.2}, {:.2}]  avg speed={:.2} m/s  joints=0 (not wired)",
        finite, total_dyn, min_y, max_y, avg_speed
    );
}


