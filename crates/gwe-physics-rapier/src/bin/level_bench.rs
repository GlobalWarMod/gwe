//! Level collision benchmark: loads a real GlobalWar `level.cform` (X-Ray collision
//! triangles), builds a Rapier static trimesh, spawns capsule character controllers on
//! walkable surfaces, steps the world at `--hz` and casts `--rays` rays per step.
//!
//! Usage:
//!   level_bench [--root DIR] [--level NAME] [--bodies N] [--rays N] [--steps M]
//!               [--hz HZ] [--limit-faces K] [--warmup W]
//!
//! `--limit-faces K` keeps a uniform stride subsample of the cform triangles (every
//! `ceil(faces / K)`-th triangle) so that meshes too heavy to build/simulate in full
//! can still be exercised with even spatial coverage.

use std::time::Instant;

use gwe_assets::AssetRoot;
use gwe_assets_xray::CformMesh;
use gwe_physics::{
    BodyDesc, CharacterControllerDesc, CharacterId, ColliderShape, PhysicsWorld, Vec3,
};
use gwe_physics_rapier::RapierPhysicsWorld;

/// Character capsule center height above the ground plane for the 1.8 m human capsule.
const CAPSULE_CENTER: f32 = 0.90;

// ---------------------------------------------------------------------------
// Process memory (Windows only; other platforms report `n/a`).
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod proc_mem {
    use core::ffi::c_void;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    /// Returns `(working_set_bytes, peak_working_set_bytes)` of the current process.
    pub fn working_set() -> Option<(usize, usize)> {
        let mut c = ProcessMemoryCounters::default();
        c.cb = core::mem::size_of::<ProcessMemoryCounters>() as u32;
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
        if ok != 0 {
            Some((c.working_set_size, c.peak_working_set_size))
        } else {
            None
        }
    }
}

#[cfg(not(windows))]
mod proc_mem {
    pub fn working_set() -> Option<(usize, usize)> {
        None
    }
}

fn mem_working_mb() -> Option<f64> {
    proc_mem::working_set().map(|(ws, _)| ws as f64 / (1024.0 * 1024.0))
}

fn mem_peak_mb() -> Option<f64> {
    proc_mem::working_set().map(|(_, peak)| peak as f64 / (1024.0 * 1024.0))
}

fn fmt_mb(v: Option<f64>) -> String {
    match v {
        Some(mb) => format!("{mb:.1}"),
        None => "n/a".to_owned(),
    }
}

// ---------------------------------------------------------------------------
// Deterministic RNG (xorshift64*).
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    fn unit(&mut self) -> f32 {
        self.next_u32() as f32 / u32::MAX as f32
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }

    fn sign(&mut self) -> f32 {
        if self.next_u32() & 1 == 0 {
            1.0
        } else {
            -1.0
        }
    }
}

// ---------------------------------------------------------------------------
// Timing helpers.
// ---------------------------------------------------------------------------

struct Stats {
    avg: f64,
    p95: f64,
    max: f64,
    min: f64,
}

impl Stats {
    fn zero() -> Self {
        Self {
            avg: 0.0,
            p95: 0.0,
            max: 0.0,
            min: 0.0,
        }
    }
}

fn stats(values: &mut [f64]) -> Stats {
    if values.is_empty() {
        return Stats::zero();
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

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1e3
}

// ---------------------------------------------------------------------------
// CLI.
// ---------------------------------------------------------------------------

struct Args {
    root: String,
    level: String,
    bodies: usize,
    rays: usize,
    steps: usize,
    hz: f32,
    limit_faces: Option<usize>,
    warmup: usize,
}

const USAGE: &str = "usage: level_bench [--root DIR] [--level NAME] [--bodies N] [--rays N] \
[--steps M] [--hz HZ] [--limit-faces K] [--warmup W]";

impl Args {
    fn parse() -> Result<Self, String> {
        let mut a = Args {
            root: r"D:\Games\GlobalWarRust".to_owned(),
            level: "factory".to_owned(),
            bodies: 200,
            rays: 2000,
            steps: 120,
            hz: 60.0,
            limit_faces: None,
            warmup: 10,
        };
        let mut it = std::env::args().skip(1);
        while let Some(arg) = it.next() {
            let mut take = |name: &str| -> Result<String, String> {
                it.next().ok_or_else(|| format!("missing value for {name}"))
            };
            match arg.as_str() {
                "--root" => a.root = take("--root")?,
                "--level" => a.level = take("--level")?,
                "--bodies" => {
                    a.bodies = take("--bodies")?
                        .parse()
                        .map_err(|_| "invalid value for --bodies")?
                }
                "--rays" => {
                    a.rays = take("--rays")?
                        .parse()
                        .map_err(|_| "invalid value for --rays")?
                }
                "--steps" => {
                    a.steps = take("--steps")?
                        .parse()
                        .map_err(|_| "invalid value for --steps")?
                }
                "--hz" => {
                    a.hz = take("--hz")?
                        .parse()
                        .map_err(|_| "invalid value for --hz")?
                }
                "--limit-faces" => {
                    let v: usize = take("--limit-faces")?
                        .parse()
                        .map_err(|_| "invalid value for --limit-faces")?;
                    a.limit_faces = if v == 0 { None } else { Some(v) };
                }
                "--warmup" => {
                    a.warmup = take("--warmup")?
                        .parse()
                        .map_err(|_| "invalid value for --warmup")?
                }
                "-h" | "--help" => {
                    println!("{USAGE}");
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        if !(a.hz.is_finite() && a.hz > 0.0) {
            return Err("--hz must be finite and > 0".into());
        }
        if a.steps == 0 {
            return Err("--steps must be > 0".into());
        }
        Ok(a)
    }
}

fn fail(msg: impl AsRef<str>) -> ! {
    eprintln!("error: {}", msg.as_ref());
    std::process::exit(2);
}

// ---------------------------------------------------------------------------
// Characters.
// ---------------------------------------------------------------------------

struct Char {
    id: CharacterId,
    spawn: Vec3,
    yaw: f32,
    speed: f32,
    fell: bool,
    blocked_steps: u64,
    total_travel: f32,
}

/// Horizontal forward vector for a yaw angle (unit length, in the XZ plane).
#[inline]
fn forward(yaw: f32) -> Vec3 {
    Vec3::new(yaw.sin(), 0.0, yaw.cos())
}

fn main() {
    let args = match Args::parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}\n{USAGE}");
            std::process::exit(2);
        }
    };
    let dt = 1.0 / args.hz;

    println!("=== GWE level physics bench (gwe-physics-rapier) ===");
    let mut world = RapierPhysicsWorld::new();
    let caps = world.capabilities();
    println!("backend          : {}", caps.backend);
    println!(
        "capabilities     : parallel={} deterministic={} trimesh={} character_controller={} joints={}",
        caps.parallel, caps.deterministic, caps.trimesh, caps.character_controller, caps.joints
    );
    let os_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    #[cfg(feature = "parallel")]
    let rayon_threads = rapier3d::rayon::current_num_threads();
    #[cfg(not(feature = "parallel"))]
    let rayon_threads = 1usize;
    println!(
        "cpu threads      : os={} rayon_pool={} (parallel feature={})",
        os_threads,
        rayon_threads,
        cfg!(feature = "parallel")
    );

    // --- 1) Read + parse level.cform -------------------------------------------------
    let root = match AssetRoot::open(&args.root) {
        Ok(r) => r,
        Err(e) => fail(format!("cannot open asset root '{}': {e}", args.root)),
    };
    let vpath = format!("levels/{}/level.cform", args.level);
    let t_read = Instant::now();
    let data = match root.read(&vpath) {
        Ok(d) => d,
        Err(e) => fail(format!("cannot read '{vpath}': {e}")),
    };
    let read_ms = elapsed_ms(t_read);
    let file_bytes = data.len();

    let t_parse = Instant::now();
    let mut mesh = match CformMesh::parse(&data) {
        Ok(m) => m,
        Err(e) => fail(format!("cannot parse '{vpath}': {e}")),
    };
    let parse_ms = elapsed_ms(t_parse);
    let mem_after_parse = mem_working_mb();
    let peak_after_parse = mem_peak_mb();
    drop(data);

    let total_verts = mesh.vertices.len();
    let total_faces = mesh.faces.len();
    let aabb = mesh.aabb;
    let aabb_min = Vec3::new(aabb[0], aabb[1], aabb[2]);
    let aabb_max = Vec3::new(aabb[3], aabb[4], aabb[5]);

    println!(
        "level            : root={} level={} path={} bytes={} ({:.1} MB)",
        args.root,
        args.level,
        vpath,
        file_bytes,
        file_bytes as f64 / (1024.0 * 1024.0)
    );
    println!(
        "cform            : version={} declared_verts={} declared_faces={} vertices={} faces={} trailing_bytes={}",
        mesh.version, mesh.declared_verts, mesh.declared_faces, total_verts, total_faces, mesh.trailing_bytes
    );
    println!(
        "cform aabb       : min=[{:.1}, {:.1}, {:.1}] max=[{:.1}, {:.1}, {:.1}] size=[{:.1}, {:.1}, {:.1}]",
        aabb[0],
        aabb[1],
        aabb[2],
        aabb[3],
        aabb[4],
        aabb[5],
        aabb[3] - aabb[0],
        aabb[4] - aabb[1],
        aabb[5] - aabb[2]
    );
    println!("read/parse       : read={read_ms:.1} ms parse={parse_ms:.1} ms (parse {:.1} MB/s)", file_bytes as f64 / 1e6 / (parse_ms / 1e3).max(1e-9));

    if total_verts == 0 || total_faces == 0 {
        fail(format!(
            "cform '{vpath}' has no geometry (vertices={total_verts}, faces={total_faces})"
        ));
    }

    // --- 2) Build the trimesh shape (optional uniform stride subsample) ---------------
    let t_prep = Instant::now();
    let (stride, limit_active) = match args.limit_faces {
        Some(limit) if limit < total_faces => (total_faces.div_ceil(limit), true),
        _ => (1usize, false),
    };
    let mut remap = vec![u32::MAX; total_verts];
    let mut verts: Vec<Vec3> = Vec::with_capacity(total_verts / stride + 16);
    let mut indices: Vec<[u32; 3]> = Vec::with_capacity(total_faces / stride + 16);
    let mut skipped_invalid: usize = 0;
    let mut dropped_by_stride: usize = 0;
    for (fi, face) in mesh.faces.iter().enumerate() {
        if stride > 1 && fi % stride != 0 {
            dropped_by_stride += 1;
            continue;
        }
        let mut tri = [0u32; 3];
        let mut ok = true;
        for (k, &vi) in face.v.iter().enumerate() {
            let Some(src) = mesh.vertices.get(vi as usize) else {
                ok = false;
                break;
            };
            if !src[0].is_finite() || !src[1].is_finite() || !src[2].is_finite() {
                ok = false;
                break;
            }
            let slot = &mut remap[vi as usize];
            if *slot == u32::MAX {
                *slot = verts.len() as u32;
                verts.push(Vec3::new(src[0], src[1], src[2]));
            }
            tri[k] = *slot;
        }
        if !ok {
            skipped_invalid += 1;
            continue;
        }
        indices.push(tri);
    }
    let prep_ms = elapsed_ms(t_prep);
    // Faces and the remap table are not needed anymore; keep original vertices for spawn
    // probing (sampling real cform vertices).
    mesh.faces = Vec::new();
    drop(remap);
    let verts_used = verts.len();
    let tris_used = indices.len();
    if tris_used == 0 {
        fail("no valid cform triangles left to build a trimesh from");
    }
    println!(
        "mesh             : tris_used={} verts_used={} stride={} limit_active={} dropped_by_stride={} invalid_skipped={} prep={:.1} ms",
        tris_used, verts_used, stride, limit_active, dropped_by_stride, skipped_invalid, prep_ms
    );

    let shape = ColliderShape::trimesh(verts, indices);
    let t_build = Instant::now();
    let terrain = match world.add_body(&BodyDesc::static_body(shape).with_material(0.9, 0.0)) {
        Ok(b) => b,
        Err(e) => fail(format!("trimesh body rejected: {e}")),
    };
    let build_ms = elapsed_ms(t_build);
    let mem_after_build = mem_working_mb();
    let peak_after_build = mem_peak_mb();
    println!(
        "trimesh build    : {build_ms:.1} ms  (terrain body {terrain:?}, total build+prep {:.1} ms)",
        prep_ms + build_ms
    );
    println!(
        "memory (MB WS)   : after_parse={} peak_parse={} after_trimesh={} peak={}",
        fmt_mb(mem_after_parse),
        fmt_mb(peak_after_parse),
        fmt_mb(mem_after_build),
        fmt_mb(peak_after_build)
    );

    // One step so the broad-phase BVH sees the newly added terrain (see contract docs).
    let t_first = Instant::now();
    world.step(dt);
    let first_step_ms = elapsed_ms(t_first);
    println!("first step       : {first_step_ms:.1} ms (broad-phase insertion of terrain)");

    // --- 3) Spawn characters on walkable cform surfaces --------------------------------
    let t_spawn = Instant::now();
    let mut spawn_rng = Rng(0x1234_5678_9ABC_DEF1);
    let mut probe_tries: usize = 0;
    let mut probe_hits: usize = 0;
    let mut probe_walkable: usize = 0;
    let mut headroom_rejected: usize = 0;
    let mut spawns: Vec<Vec3> = Vec::with_capacity(args.bodies);
    let sep_schedule = [2.0f32, 1.2, 0.8, 0.0];
    'sep: for &sep in &sep_schedule {
        let probes = 60_000usize.max(args.bodies.saturating_mul(200));
        for _ in 0..probes {
            if spawns.len() >= args.bodies {
                break 'sep;
            }
            probe_tries += 1;
            let vi = (spawn_rng.next_u64() % total_verts as u64) as usize;
            let v = mesh.vertices[vi];
            if !(v[0].is_finite() && v[1].is_finite() && v[2].is_finite()) {
                continue;
            }
            // Drop a ray from above the sampled vertex onto the collision surface.
            let origin = Vec3::new(v[0], v[1] + 2.0, v[2]);
            let hit = world.cast_ray(origin, Vec3::new(0.0, -1.0, 0.0), 30.0);
            if !hit.hit {
                continue;
            }
            probe_hits += 1;
            if hit.normal.y < 0.7 {
                // Walkable slope: normal.y >= 0.7 ~ up to 45.6 degrees.
                continue;
            }
            probe_walkable += 1;
            let center = Vec3::new(
                hit.point.x,
                hit.point.y + CAPSULE_CENTER + 0.06,
                hit.point.z,
            );
            // Headroom check: a ray up from the capsule top must be clear for 0.6 m.
            let head = world.cast_ray(
                center + Vec3::new(0.0, CAPSULE_CENTER - 0.15, 0.0),
                Vec3::new(0.0, 1.0, 0.0),
                0.6,
            );
            if head.hit {
                headroom_rejected += 1;
                continue;
            }
            if sep > 0.0 {
                let too_close = spawns.iter().any(|p| {
                    let dx = p.x - center.x;
                    let dz = p.z - center.z;
                    dx * dx + dz * dz < sep * sep
                });
                if too_close {
                    continue;
                }
            }
            spawns.push(center);
        }
    }
    let spawn_probe_ms = elapsed_ms(t_spawn);

    let want = args.bodies.min(spawns.len());
    let mut chars: Vec<Char> = Vec::with_capacity(want);
    let mut sim_rng = Rng(0xDEAD_BEEF_CAFE_F00D);
    for (i, pos) in spawns.iter().take(want).enumerate() {
        let mut desc = CharacterControllerDesc::human(*pos);
        desc.max_step_height = 0.35;
        desc.snap_to_ground = 0.25;
        match world.create_character(&desc) {
            Ok(id) => chars.push(Char {
                id,
                spawn: *pos,
                yaw: (i as f32) * 0.618_034 * std::f32::consts::TAU,
                speed: 3.2,
                fell: false,
                blocked_steps: 0,
                total_travel: 0.0,
            }),
            Err(e) => {
                eprintln!("warning: create_character {i} failed: {e}");
            }
        }
    }
    println!(
        "spawn            : wanted={} candidates={} created={} probes={} probe_ray_hits={} walkable={} headroom_rejected={} probe_time={:.1} ms",
        args.bodies,
        spawns.len(),
        chars.len(),
        probe_tries,
        probe_hits,
        probe_walkable,
        headroom_rejected,
        spawn_probe_ms
    );
    if chars.is_empty() {
        fail("no characters could be spawned (no walkable surface found)");
    }
    let mem_after_spawn = mem_working_mb();
    let peak_after_spawn = mem_peak_mb();

    // --- 4) Warmup: let characters settle on the surface --------------------------------
    for _ in 0..args.warmup {
        for ch in &mut chars {
            if ch.fell {
                continue;
            }
            let vel = forward(ch.yaw) * 0.0;
            let _ = world.move_character(ch.id, vel, dt);
        }
        world.step(dt);
    }
    // Reset per-character counters so warmup is not part of the measured workload.
    for ch in &mut chars {
        ch.total_travel = 0.0;
        ch.blocked_steps = 0;
    }

    // --- 5) Measured loop ----------------------------------------------------------------
    let mut ray_rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut total_ms = Vec::with_capacity(args.steps);
    let mut chars_ms = Vec::with_capacity(args.steps);
    let mut step_ms = Vec::with_capacity(args.steps);
    let mut rays_ms = Vec::with_capacity(args.steps);

    let mut grounded_count: u64 = 0;
    let mut char_samples: u64 = 0;
    let mut char_collisions: u64 = 0;
    let mut char_level_collisions: u64 = 0;
    let mut char_char_collisions: u64 = 0;
    let mut char_travel: f32 = 0.0;
    let mut blocked_events: u64 = 0;
    let mut move_errors: u64 = 0;
    let mut fell_events: u64 = 0;

    // Ray categories: 0 = down from character, 1 = forward from character eye,
    // 2 = random scatter inside the level AABB.
    let mut ray_cat_count = [0u64; 3];
    let mut ray_cat_hits = [0u64; 3];
    let mut ray_hits: u64 = 0;

    let fall_limit_y = aabb_min.y - 20.0;
    let char_height = CharacterControllerDesc::human(Vec3::ZERO).total_height();

    for _step in 0..args.steps {
        let t_frame = Instant::now();

        // 1) Characters walk and steer around obstacles.
        let t0 = Instant::now();
        for ch in &mut chars {
            if ch.fell {
                continue;
            }
            // Gentle wander so paths are not perfectly straight.
            ch.yaw += sim_rng.range(-0.08, 0.08);
            let vel = forward(ch.yaw) * ch.speed;
            let res = match world.move_character(ch.id, vel, dt) {
                Ok(r) => r,
                Err(_) => {
                    move_errors += 1;
                    ch.fell = true;
                    fell_events += 1;
                    continue;
                }
            };
            let horiz = Vec3::new(res.translation.x, 0.0, res.translation.z).length();
            ch.total_travel += horiz;
            char_travel += horiz;
            char_samples += 1;
            grounded_count += res.grounded as u64;
            char_collisions += res.collisions.len() as u64;
            for c in &res.collisions {
                if c.character.is_some() {
                    char_char_collisions += 1;
                } else {
                    char_level_collisions += 1;
                }
            }
            let expected = ch.speed * dt;
            if horiz < 0.35 * expected {
                ch.blocked_steps += 1;
                blocked_events += 1;
                // Turn sharply away from the obstacle.
                ch.yaw += sim_rng.sign() * sim_rng.range(0.8, 2.6);
            }
            if let Some(pos) = world.character_position(ch.id) {
                if !pos.is_finite() || pos.y < fall_limit_y {
                    ch.fell = true;
                    fell_events += 1;
                }
            } else {
                ch.fell = true;
                fell_events += 1;
            }
        }
        chars_ms.push(elapsed_ms(t0));

        // 2) World step (broad-phase / narrow-phase / solver / kinematic propagation).
        let t1 = Instant::now();
        world.step(dt);
        step_ms.push(elapsed_ms(t1));

        // 3) Ray casts against the fresh query state.
        let t2 = Instant::now();
        let any_active = chars.iter().any(|c| !c.fell);
        for r in 0..args.rays {
            let cat = if any_active { r % 3 } else { 2 };
            let result = match cat {
                0 => {
                    // Downward ray from a character's head with lateral jitter.
                    let ch = &chars[(ray_rng.next_u64() % chars.len() as u64) as usize];
                    let pos = world.character_position(ch.id).unwrap_or(ch.spawn);
                    let origin = Vec3::new(
                        pos.x + ray_rng.range(-1.5, 1.5),
                        pos.y + ray_rng.range(0.8, 1.8),
                        pos.z + ray_rng.range(-1.5, 1.5),
                    );
                    let dir = Vec3::new(
                        ray_rng.range(-0.45, 0.45),
                        -1.0,
                        ray_rng.range(-0.45, 0.45),
                    );
                    world.cast_ray(origin, dir, 50.0)
                }
                1 => {
                    // Forward-ish ray from the character's eye along the movement yaw.
                    let ch = &chars[(ray_rng.next_u64() % chars.len() as u64) as usize];
                    let pos = world.character_position(ch.id).unwrap_or(ch.spawn);
                    let eye = Vec3::new(pos.x, pos.y + 0.6, pos.z);
                    let yaw = ch.yaw + ray_rng.range(-0.5, 0.5);
                    let pitch = ray_rng.range(-0.55, 0.15);
                    let cp = pitch.cos();
                    let dir = Vec3::new(yaw.sin() * cp, pitch.sin(), yaw.cos() * cp);
                    world.cast_ray(eye, dir, 60.0)
                }
                _ => {
                    // Random scatter ray inside the level bounding box.
                    let origin = Vec3::new(
                        ray_rng.range(aabb_min.x, aabb_max.x),
                        ray_rng.range(aabb_min.y, aabb_max.y),
                        ray_rng.range(aabb_min.z, aabb_max.z),
                    );
                    let dir = Vec3::new(
                        ray_rng.range(-0.5, 0.5),
                        -1.0,
                        ray_rng.range(-0.5, 0.5),
                    );
                    world.cast_ray(origin, dir, 150.0)
                }
            };
            ray_cat_count[cat] += 1;
            if result.hit {
                ray_cat_hits[cat] += 1;
                ray_hits += 1;
            }
        }
        rays_ms.push(elapsed_ms(t2));

        total_ms.push(elapsed_ms(t_frame));
    }

    // --- 6) Aggregate & report ------------------------------------------------------------
    let total = stats(&mut total_ms);
    let chars_st = stats(&mut chars_ms);
    let step_st = stats(&mut step_ms);
    let rays_st = stats(&mut rays_ms);
    let mem_after_sim = mem_working_mb();
    let peak_after_sim = mem_peak_mb();

    let world_stats = world.stats();

    // Final character state classification.
    let mut finite_chars = 0usize;
    let mut fell_chars = 0usize;
    let mut valid_final = 0usize;
    let mut stuck_chars = 0usize;
    let mut avg_final_dist = 0.0f32;
    let mut avg_total_travel = 0.0f32;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_z = f32::INFINITY;
    let mut max_z = f32::NEG_INFINITY;
    for ch in &chars {
        let Some(pos) = world.character_position(ch.id) else {
            continue;
        };
        if pos.is_finite() {
            finite_chars += 1;
        }
        let fell = ch.fell || !pos.is_finite() || pos.y < fall_limit_y;
        if fell {
            fell_chars += 1;
        } else {
            let inside = pos.x >= aabb[0] - 10.0
                && pos.x <= aabb[3] + 10.0
                && pos.y >= aabb[1] - 2.0
                && pos.y <= aabb[4] + 10.0
                && pos.z >= aabb[2] - 10.0
                && pos.z <= aabb[5] + 10.0;
            if inside {
                valid_final += 1;
            }
            if ch.total_travel < 1.0 {
                stuck_chars += 1;
            }
        }
        let dx = pos.x - ch.spawn.x;
        let dz = pos.z - ch.spawn.z;
        avg_final_dist += (dx * dx + dz * dz).sqrt();
        avg_total_travel += ch.total_travel;
        min_y = min_y.min(pos.y);
        max_y = max_y.max(pos.y);
        min_x = min_x.min(pos.x);
        max_x = max_x.max(pos.x);
        min_z = min_z.min(pos.z);
        max_z = max_z.max(pos.z);
    }
    let n = chars.len().max(1) as f32;
    avg_final_dist /= n;
    avg_total_travel /= n;

    let total_rays = args.rays as u64 * args.steps as u64;
    let total_ray_ms: f64 = rays_ms.iter().sum();
    let rays_per_sec = if total_ray_ms > 0.0 {
        total_rays as f64 / (total_ray_ms / 1e3)
    } else {
        0.0
    };
    let hit_rate = if total_rays > 0 {
        ray_hits as f64 / total_rays as f64 * 100.0
    } else {
        0.0
    };

    println!();
    println!(
        "scenario         : bodies={} (created {}) rays/step={} steps={} hz={:.0} dt={:.5}s warmup={}",
        args.bodies,
        chars.len(),
        args.rays,
        args.steps,
        args.hz,
        dt,
        args.warmup
    );
    println!(
        "world stats      : bodies={} colliders={} characters={} steps={}",
        world.body_count(),
        world_stats.colliders,
        world_stats.characters,
        world_stats.steps
    );
    println!(
        "memory (MB WS)   : after_spawn={} peak={} after_sim={} peak={}",
        fmt_mb(mem_after_spawn),
        fmt_mb(peak_after_spawn),
        fmt_mb(mem_after_sim),
        fmt_mb(peak_after_sim)
    );
    println!();
    println!("-- per-step timings (ms) --");
    println!(
        "total frame      : avg {:.3}  p95 {:.3}  max {:.3}  min {:.3}",
        total.avg, total.p95, total.max, total.min
    );
    println!(
        "  characters ({:>4}) : avg {:.3}  p95 {:.3}  max {:.3}   => {:.3} ms per 200 characters",
        chars.len(),
        chars_st.avg,
        chars_st.p95,
        chars_st.max,
        if !chars.is_empty() {
            chars_st.avg * 200.0 / chars.len() as f64
        } else {
            0.0
        }
    );
    println!(
        "  world.step     : avg {:.3}  p95 {:.3}  max {:.3}",
        step_st.avg, step_st.p95, step_st.max
    );
    println!(
        "  ray casts ({:>4}): avg {:.3}  p95 {:.3}  max {:.3}   => {:.0} rays/sec ({:.2} us/ray)",
        args.rays,
        rays_st.avg,
        rays_st.p95,
        rays_st.max,
        rays_per_sec,
        if total_rays > 0 {
            total_ray_ms * 1e3 / total_rays as f64
        } else {
            0.0
        }
    );
    println!();
    println!("-- scenario counters --");
    println!(
        "characters       : grounded={:.1}%  avg travel/step={:.3} m  collisions/step={:.2} (level={:.2} char={:.2})  moved={:.2} m/s  blocked_events/step={:.2}",
        if char_samples > 0 {
            grounded_count as f64 / char_samples as f64 * 100.0
        } else {
            0.0
        },
        if char_samples > 0 {
            char_travel as f64 / char_samples as f64
        } else {
            0.0
        },
        if args.steps > 0 {
            char_collisions as f64 / args.steps as f64
        } else {
            0.0
        },
        if args.steps > 0 {
            char_level_collisions as f64 / args.steps as f64
        } else {
            0.0
        },
        if args.steps > 0 {
            char_char_collisions as f64 / args.steps as f64
        } else {
            0.0
        },
        if char_samples > 0 {
            char_travel as f64 / (dt as f64 * char_samples as f64)
        } else {
            0.0
        },
        blocked_events as f64 / args.steps as f64
    );
    println!(
        "final state      : finite={} fell={} valid_final={} stuck(<1m travel)={} blocked_char_steps={} move_errors={} fell_events={}",
        finite_chars,
        fell_chars,
        valid_final,
        stuck_chars,
        chars.iter().map(|c| c.blocked_steps).sum::<u64>(),
        move_errors,
        fell_events
    );
    println!(
        "travel           : avg total travel={:.1} m  avg final dist from spawn={:.1} m  capsule_height={:.2} m",
        avg_total_travel, avg_final_dist, char_height
    );
    println!(
        "final positions  : x=[{:.1}, {:.1}] y=[{:.1}, {:.1}] z=[{:.1}, {:.1}]",
        min_x, max_x, min_y, max_y, min_z, max_z
    );
    println!(
        "ray casts        : hits={} ({:.1}%)",
        ray_hits, hit_rate
    );
    for (i, name) in ["down_from_char", "forward_from_char", "scatter_aabb"]
        .iter()
        .enumerate()
    {
        let cnt = ray_cat_count[i];
        let hits = ray_cat_hits[i];
        println!(
            "  {:>17}: rays={} hits={} ({:.1}%)",
            name,
            cnt,
            hits,
            if cnt > 0 {
                hits as f64 / cnt as f64 * 100.0
            } else {
                0.0
            }
        );
    }
}
