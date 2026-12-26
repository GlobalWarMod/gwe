//! Level collision benchmark: loads a real GlobalWar `level.cform` (X-Ray collision
//! triangles), builds a Rapier static trimesh, spawns capsule character controllers on
//! walkable surfaces, steps the world at `--hz` and casts `--rays` rays per step.
//!
//! Usage:
//!   level_bench [--root DIR] [--level NAME] [--bodies N] [--rays N] [--steps M]
//!               [--hz HZ] [--limit-faces K] [--warmup W]
//!               [--mode full|fast|batch-full|batch-fast|all] [--threads N]
//!               [--profile off|metrics|tracy|all] [--metrics-out PATH]
//!
//! `--mode` selects how the characters are moved:
//!
//! * `full`        — `move_character` loop, `ControllerMode::Full` (Rapier KCC, shape casts);
//! * `fast`        — `move_character` loop, `ControllerMode::Fast` (ray-based controller);
//! * `batch-full`  — `move_characters_batch`, `ControllerMode::Full` (parallel shape casts);
//! * `batch-fast`  — `move_characters_batch`, `ControllerMode::Fast` (recommended);
//! * `all`         — runs all four and prints a comparison table (default).
//!
//! `--threads N` caps the rayon pool (`RAYON_NUM_THREADS`), useful to measure scaling.
//!
//! `--limit-faces K` keeps a uniform stride subsample of the cform triangles (every
//! `ceil(faces / K)`-th triangle) so that meshes too heavy to build/simulate in full
//! can still be exercised with even spatial coverage.
//!
//! `--profile MODE` (default: the `GWE_PROFILE` environment variable, else `off`) selects
//! the `gwe-profiler` runtime mode. Every measured step runs inside a `level_bench/step`
//! zone and ends with `frame_mark!()`, so the physics zones emitted by the adapter
//! (`phys/step`, `phys/characters_batch`, `phys/character_move`, `phys/raycast`,
//! `phys/overlap`, `phys/build_trimesh`) land in the profiler table. With `metrics`/`all`
//! the table is printed after the run and `--metrics-out PATH` writes it as JSON; with
//! `off` nothing profiler-related is printed or written. `tracy`/`all` emit Tracy zones,
//! frames and plots and need the `tracy` Cargo feature of `gwe-physics-rapier`.

use std::time::Instant;

use gwe_assets::AssetRoot;
use gwe_assets_xray::{
    build_cform_trimesh, classify_cform_detailed, CformMesh, GameMaterials, MaterialTable,
};
use gwe_physics::{
    BodyDesc, CharacterControllerDesc, CharacterId, CharacterMoveRequest, ColliderShape,
    ControllerMode, PhysicsWorld, Vec3,
};
use gwe_physics_rapier::RapierPhysicsWorld;
use gwe_profiler::{ProfileConfig, ProfileMode};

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

/// Character-movement strategy exercised by one run.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Full,
    Fast,
    BatchFull,
    BatchFast,
}

impl Mode {
    fn all() -> [Mode; 4] {
        [Mode::Full, Mode::Fast, Mode::BatchFull, Mode::BatchFast]
    }

    fn label(self) -> &'static str {
        match self {
            Mode::Full => "full",
            Mode::Fast => "fast",
            Mode::BatchFull => "batch-full",
            Mode::BatchFast => "batch-fast",
        }
    }

    fn controller(self) -> ControllerMode {
        match self {
            Mode::Full | Mode::BatchFull => ControllerMode::Full,
            Mode::Fast | Mode::BatchFast => ControllerMode::Fast,
        }
    }

    fn is_batch(self) -> bool {
        matches!(self, Mode::BatchFull | Mode::BatchFast)
    }
}

/// Plan 55 M1: which geometry the bench physics trimesh is built from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GeometryMode {
    /// Raw CFORM faces (every face, no material classification) — the pre-M1
    /// bench scene.
    Raw,
    /// Game geometry: foliage cards removed with the same `gamemtl.xr`
    /// classification as the game loader (`gwe_sim` / `gwe_assets_xray`).
    Game,
}

impl GeometryMode {
    fn label(self) -> &'static str {
        match self {
            GeometryMode::Raw => "raw",
            GeometryMode::Game => "game",
        }
    }

    /// Mode tag of the geometry revision (`1` = game, same as `gwe_sim`).
    fn revision_tag(self) -> u8 {
        match self {
            GeometryMode::Raw => 0,
            GeometryMode::Game => 1,
        }
    }
}

/// Geometry revision: FNV-1a 64 over the mode tag, triangle count, vertex
/// count, vertex coordinates and triangle indices. `gwe_sim::sim::geometry_revision`
/// computes the same value for the `game` mode, so the graphical profile,
/// `WorldSim` and `level_bench` report one label for one level.
fn geometry_revision(mode: GeometryMode, verts: &[Vec3], indices: &[[u32; 3]]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    fn mix(h: &mut u64, bytes: &[u8]) {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(FNV_PRIME);
        }
    }
    let mut h = FNV_OFFSET;
    mix(&mut h, &[mode.revision_tag()]);
    mix(&mut h, &(verts.len() as u64).to_le_bytes());
    mix(&mut h, &(indices.len() as u64).to_le_bytes());
    for v in verts {
        mix(&mut h, &v.x.to_bits().to_le_bytes());
        mix(&mut h, &v.y.to_bits().to_le_bytes());
        mix(&mut h, &v.z.to_bits().to_le_bytes());
    }
    for t in indices {
        mix(&mut h, &t[0].to_le_bytes());
        mix(&mut h, &t[1].to_le_bytes());
        mix(&mut h, &t[2].to_le_bytes());
    }
    h
}

/// Result of the geometry build of one bench run.
struct GeometryBuild {
    verts: Vec<Vec3>,
    indices: Vec<[u32; 3]>,
    /// Faces of the source mesh classified as foliage (game mode only).
    foliage_faces: usize,
    /// Faces kept in the trimesh before rejection (game mode: solid faces;
    /// raw mode: all faces minus the stride drop).
    solid_faces: usize,
    /// Foliage classification source (`table`, `table-no-foliage`,
    /// `fallback-no-table`, `fallback-table-error`; `raw` for the raw mode).
    source: &'static str,
    /// Game material table state (`parsed`, `absent`, `unreadable`, `raw`).
    gamemtl: &'static str,
    stride: usize,
    dropped_by_stride: usize,
    skipped_invalid: usize,
    revision: u64,
}

/// Builds the physics trimesh of the bench for `mode` (plan 55 M1).
///
/// * [`GeometryMode::Raw`]: the pre-M1 loop over every CFORM face (uniform
///   stride subsample with `limit_faces`, invalid faces skipped, no material
///   classification);
/// * [`GeometryMode::Game`]: `classify_cform_detailed` with the `gamemtl.xr`
///   table (exactly the game loader's classification) and
///   `build_cform_trimesh` over the solid faces, the stride applied to the
///   solid face list.
fn build_geometry(
    mesh: &CformMesh,
    mode: GeometryMode,
    table: MaterialTable<'_>,
    limit_faces: Option<usize>,
) -> Result<GeometryBuild, String> {
    let total_verts = mesh.vertices.len();
    let total_faces = mesh.faces.len();
    if total_verts == 0 || total_faces == 0 {
        return Err(format!(
            "cform has no geometry (vertices={total_verts}, faces={total_faces})"
        ));
    }
    match mode {
        GeometryMode::Raw => {
            let (stride, _limit_active) = match limit_faces {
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
            if indices.is_empty() {
                return Err("no valid cform triangles left to build a trimesh from".into());
            }
            let revision = geometry_revision(mode, &verts, &indices);
            Ok(GeometryBuild {
                verts,
                indices,
                foliage_faces: 0,
                solid_faces: total_faces - dropped_by_stride,
                source: "raw",
                gamemtl: "raw",
                stride,
                dropped_by_stride,
                skipped_invalid,
                revision,
            })
        }
        GeometryMode::Game => {
            let veg = classify_cform_detailed(mesh, table);
            let solid_total = veg.solid_faces.len();
            let (stride, _limit_active) = match limit_faces {
                Some(limit) if limit < solid_total => (solid_total.div_ceil(limit), true),
                _ => (1usize, false),
            };
            let picked: Vec<u32> = if stride > 1 {
                veg.solid_faces
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| i % stride == 0)
                    .map(|(_, &fi)| fi)
                    .collect()
            } else {
                veg.solid_faces.clone()
            };
            let dropped_by_stride = solid_total - picked.len();
            let trimesh = build_cform_trimesh(mesh, &picked);
            let skipped_invalid = trimesh.rejected.total();
            let verts: Vec<Vec3> = trimesh
                .vertices
                .iter()
                .map(|v| Vec3::new(v[0], v[1], v[2]))
                .collect();
            let indices = trimesh.indices;
            if indices.is_empty() {
                return Err("no valid cform triangles left to build a trimesh from".into());
            }
            let source = if veg.source.table_error() {
                "fallback-table-error"
            } else if veg.source.table_present() {
                if veg.foliage_ids.is_empty() {
                    "table-no-foliage"
                } else {
                    "table"
                }
            } else {
                "fallback-no-table"
            };
            let gamemtl = match table {
                MaterialTable::Parsed(_) => "parsed",
                MaterialTable::Unreadable => "unreadable",
                MaterialTable::Absent => "absent",
            };
            let revision = geometry_revision(mode, &verts, &indices);
            Ok(GeometryBuild {
                verts,
                indices,
                foliage_faces: veg.foliage_faces.len(),
                solid_faces: solid_total,
                source,
                gamemtl,
                stride,
                dropped_by_stride,
                skipped_invalid,
                revision,
            })
        }
    }
}

struct Args {
    root: String,
    level: String,
    bodies: usize,
    rays: usize,
    steps: usize,
    hz: f32,
    limit_faces: Option<usize>,
    warmup: usize,
    modes: Vec<Mode>,
    threads: Option<usize>,
    /// `gwe-profiler` runtime mode (`--profile`, else `GWE_PROFILE`, else `off`).
    profile: ProfileMode,
    /// Where the profiler JSON snapshot is written (`--metrics-out`).
    metrics_out: Option<String>,
    /// Plan 55 M1: geometry mode (`--geometry raw|game`, default `game`).
    geometry: GeometryMode,
}

const USAGE: &str = "usage: level_bench [--root DIR] [--level NAME] [--bodies N] [--rays N] \
[--steps M] [--hz HZ] [--limit-faces K] [--warmup W] \
[--mode full|fast|batch-full|batch-fast|all] [--threads N] \
[--mode full|fast|batch-full|batch-fast|all] [--threads N] \
[--geometry raw|game] [--profile off|metrics|tracy|all] [--metrics-out PATH]";
/// `GWE_PROFILE` as the default profiling mode (`off` when unset/empty).
fn profile_from_env() -> Result<ProfileMode, String> {
    match std::env::var("GWE_PROFILE") {
        Ok(v) if !v.trim().is_empty() => ProfileMode::parse(&v).ok_or_else(|| {
            format!("invalid GWE_PROFILE value '{v}' (expected off|metrics|tracy|all)")
        }),
        _ => Ok(ProfileMode::Off),
    }
}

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
            modes: Mode::all().to_vec(),
            threads: None,
            profile: profile_from_env()?,
            metrics_out: None,
            geometry: GeometryMode::Game,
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
                "--mode" => {
                    let v = take("--mode")?;
                    a.modes = match v.as_str() {
                        "all" => Mode::all().to_vec(),
                        "full" => vec![Mode::Full],
                        "fast" => vec![Mode::Fast],
                        "batch-full" | "batch" => vec![Mode::BatchFull],
                        "batch-fast" => vec![Mode::BatchFast],
                        other => return Err(format!("unknown mode: {other}")),
                    };
                }
                "--geometry" => {
                    let v = take("--geometry")?;
                    a.geometry = match v.as_str() {
                        "raw" => GeometryMode::Raw,
                        "game" => GeometryMode::Game,
                        other => return Err(format!("unknown geometry: {other}")),
                    };
                }
                "--threads" => {
                    let v: usize = take("--threads")?
                        .parse()
                        .map_err(|_| "invalid value for --threads")?;
                    a.threads = if v == 0 { None } else { Some(v) };
                }
                "--profile" => {
                    let v = take("--profile")?;
                    a.profile = ProfileMode::parse(&v)
                        .ok_or_else(|| format!("invalid value for --profile: {v}"))?;
                }
                "--metrics-out" => a.metrics_out = Some(take("--metrics-out")?),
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
    /// Previous capsule-centre y (diagnostic: falling vs hovering while not grounded).
    last_y: f32,
    /// Current open run of consecutive airborne ticks.
    fall_run: u32,
    /// Longest closed airborne episode (ticks).
    fall_run_max: u32,
    /// Closed airborne episodes.
    fall_runs: u32,
    /// Total airborne ticks of every episode (closed + open).
    fall_ticks: u32,
    /// Per-character RNG stream (plan 55 M1): identical single and batch runs
    /// because each character consumes only its own stream in a fixed order.
    rng: Rng,
}

/// Yaw wander of one tick (consumes one value of the character's own stream).
#[inline]
fn wander_delta(rng: &mut Rng) -> f32 {
    rng.range(-0.08, 0.08)
}

/// Sharp turn away from an obstacle (consumes two values of the character's stream).
#[inline]
fn blocked_turn(rng: &mut Rng) -> f32 {
    rng.sign() * rng.range(0.8, 2.6)
}

/// Plan 55 M1: airborne episode accounting. `closed` are the finished episode
/// lengths, `open` is the still-running episode. Returns
/// `(closed_episodes, airborne_ticks_sum, max_episode)`; the open episode is
/// counted in `airborne_ticks_sum` and in `max_episode`, so a run that ends
/// mid-fall (or a character removed mid-fall) is accounted consistently.
#[cfg(test)]
fn fall_episode_stats(closed: &[u32], open: u32) -> (u64, u32, u32) {
    let completed = closed.len() as u64;
    let sum: u32 = closed.iter().sum::<u32>() + open;
    let max = closed.iter().copied().max().unwrap_or(0).max(open);
    (completed, sum, max)
}
/// Closes the open airborne episode of `ch` (grounded again, fell out of the
/// world or was removed mid-fall): the episode is counted in `fall_runs` and
/// in `fall_run_max`, so it stays accounted consistently.
#[inline]
fn close_open_fall(ch: &mut Char) {
    if ch.fall_run > 0 {
        ch.fall_run_max = ch.fall_run_max.max(ch.fall_run);
        ch.fall_runs += 1;
        ch.fall_run = 0;
    }
}
/// Horizontal forward vector for a yaw angle (unit length, in the XZ plane).
#[inline]
fn forward(yaw: f32) -> Vec3 {
    Vec3::new(yaw.sin(), 0.0, yaw.cos())
}

// ---------------------------------------------------------------------------
// Level data (parsed once, shared by every mode run).
// ---------------------------------------------------------------------------

struct LevelData {
    verts: Vec<Vec3>,
    indices: Vec<[u32; 3]>,
    /// Raw cform vertices, kept for spawn probing (sampling real cform vertices).
    raw_verts: Vec<[f32; 3]>,
    aabb: [f32; 6],
    aabb_min: Vec3,
    aabb_max: Vec3,
    total_verts: usize,
    /// Plan 55 M1: geometry mode label (`raw` / `game`).
    geometry_mode: &'static str,
    /// Plan 55 M1: geometry revision of the physics trimesh.
    geometry_revision: u64,
}

// ---------------------------------------------------------------------------
// Report of one mode run.
// ---------------------------------------------------------------------------

struct Report {
    mode: &'static str,
    /// Plan 55 M1: geometry mode and revision of the physics trimesh.
    geometry_mode: &'static str,
    geometry_revision: u64,
    created: usize,
    total: Stats,
    chars: Stats,
    step: Stats,
    rays: Stats,
    rays_per_sec: f64,
    us_per_ray: f64,
    grounded_pct: f64,
    /// Non-grounded samples where the capsule was really descending (free fall).
    ng_falling_pct: f64,
    /// Non-grounded samples where the capsule did not descend (standing over a gap or the
    /// ground probe found nothing within the snap range).
    ng_hover_pct: f64,
    /// Closed airborne episodes (grounded again, or closed by a fall-out /
    /// removal); plan 55 M1: a 2-tick and a 3-tick fall give `2` episodes.
    fall_runs: u64,
    /// Longest airborne episode in ticks over the closed **and** the open
    /// episodes (`2 + 3` ticks -> `3`).
    max_fall_run: u32,
    /// Airborne ticks of the still-open episode at the end of the run.
    fall_open: u32,
    /// Total airborne ticks over every episode (closed + open; `2 + 3` -> `5`).
    fall_ticks_sum: u32,
    /// Eye rays (cast from inside the own capsule) that hit the owner: must be
    /// 0 with the owner excluded.
    eye_self_hits: u64,
    /// Eye rays cast with the owner excluded.
    eye_rays: u64,
    collisions_per_step: f64,
    level_collisions_per_step: f64,
    char_collisions_per_step: f64,
    travel_per_step: f64,
    moved_mps: f64,
    blocked_per_step: f64,
    finite_chars: usize,
    fell_chars: usize,
    valid_final: usize,
    stuck_chars: usize,
    blocked_char_steps: u64,
    move_errors: u64,
    fell_events: u64,
    avg_total_travel: f32,
    avg_final_dist: f32,
    ray_hits: u64,
    total_rays: u64,
    peak_mb: Option<f64>,
    ws_mb: Option<f64>,
    world_steps: u64,
    colliders: u32,
    characters: u32,
    build_ms: f64,
}

fn main() {
    let args = match Args::parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}\n{USAGE}");
            std::process::exit(2);
        }
    };
    // Must happen before rayon initialises its global pool.
    if let Some(threads) = args.threads {
        std::env::set_var("RAYON_NUM_THREADS", threads.to_string());
    }
    let dt = 1.0 / args.hz;

    // Profiler first: the trimesh build, every measured physics step and the ray casts of
    // the adapter land in its aggregates. With `off` every zone is a single branch.
    gwe_profiler::init(ProfileConfig {
        mode: args.profile,
        ..ProfileConfig::default()
    });
    if args.profile != ProfileMode::Off {
        // Rare event: a Tracy message that marks the run on the timeline.
        gwe_profiler::tracy_message!(
            "level_bench: level={} bodies={} rays={} steps={} profile={}",
            args.level,
            args.bodies,
            args.rays,
            args.steps,
            args.profile.as_str()
        );
    }

    println!("=== GWE level physics bench (gwe-physics-rapier) ===");
    let caps = RapierPhysicsWorld::new().capabilities();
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
        "cpu threads      : os={} rayon_pool={} (parallel feature={} threads_override={:?})",
        os_threads,
        rayon_threads,
        cfg!(feature = "parallel"),
        args.threads
    );
    if args.profile != ProfileMode::Off {
        println!(
            "profile          : mode={} tracy_feature={} metrics_out={}",
            args.profile.as_str(),
            gwe_profiler::tracy_feature(),
            args.metrics_out.as_deref().unwrap_or("-")
        );
    }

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
    println!(
        "read/parse       : read={read_ms:.1} ms parse={parse_ms:.1} ms (parse {:.1} MB/s)",
        file_bytes as f64 / 1e6 / (parse_ms / 1e3).max(1e-9)
    );

    if total_verts == 0 || total_faces == 0 {
        fail(format!(
            "cform '{vpath}' has no geometry (vertices={total_verts}, faces={total_faces})"
        ));
    }

    // --- 2) Build the trimesh shape (plan 55 M1: explicit geometry mode) ---------------
    let t_prep = Instant::now();
    // `gamemtl.xr` table, read and classified exactly like the game loader
    // (`gwe_sim`): foliage cards are kept out of the physics trimesh in the
    // `game` geometry mode.
    let gm_read = root.read("gamemtl.xr");
    let gm_parsed = match &gm_read {
        Ok(bytes) => match GameMaterials::parse(bytes) {
            Ok(gm) => Some(gm),
            Err(e) => {
                eprintln!(
                    "warning: cannot parse 'gamemtl.xr': {e}; using the geometric foliage fallback"
                );
                None
            }
        },
        Err(_) => None,
    };
    let gm_table = match (&gm_parsed, &gm_read) {
        (Some(gm), _) => MaterialTable::Parsed(gm),
        (None, Ok(_)) => MaterialTable::Unreadable,
        (None, Err(_)) => MaterialTable::Absent,
    };
    let built = match build_geometry(&mesh, args.geometry, gm_table, args.limit_faces) {
        Ok(b) => b,
        Err(e) => fail(e),
    };
    let prep_ms = elapsed_ms(t_prep);
    let limit_active = args.limit_faces.is_some_and(|l| l < total_faces);
    mesh.faces = Vec::new();
    println!(
        "geometry         : mode={} gamemtl={} classification={} foliage_faces={} solid_faces={} revision=0x{:016x}",
        args.geometry.label(),
        built.gamemtl,
        built.source,
        built.foliage_faces,
        built.solid_faces,
        built.revision
    );
    println!(
        "mesh             : tris_used={} verts_used={} stride={} limit_active={} dropped_by_stride={} invalid_skipped={} prep={:.1} ms",
        built.indices.len(),
        built.verts.len(),
        built.stride,
        limit_active,
        built.dropped_by_stride,
        built.skipped_invalid,
        prep_ms
    );
    println!(
        "memory (MB WS)   : after_parse={} peak_parse={} after_mesh={} peak={}",
        fmt_mb(mem_after_parse),
        fmt_mb(peak_after_parse),
        fmt_mb(mem_working_mb()),
        fmt_mb(mem_peak_mb())
    );

    let level = LevelData {
        verts: built.verts,
        indices: built.indices,
        raw_verts: mesh.vertices,
        aabb,
        aabb_min,
        aabb_max,
        total_verts,
        geometry_mode: args.geometry.label(),
        geometry_revision: built.revision,
    };

    // --- 3) Run every requested mode ---------------------------------------------------
    let mut reports = Vec::new();
    for mode in &args.modes {
        let report = run_mode(&args, &level, *mode, dt);
        println!();
        println!("---- mode {} : detail ----", report.mode);
        print_report(&args, &report);
        reports.push(report);
    }

    // --- 4) Comparison table ------------------------------------------------------------
    print_table(&args, &reports);

    // --- 5) Profiler table / JSON --------------------------------------------------------
    // Only when the mode collects metrics: with `--profile off` (or `tracy`) nothing is
    // printed and no file is written.
    if args.profile.collects_metrics() {
        println!();
        gwe_profiler::print_table();
        if let Some(path) = &args.metrics_out {
            match gwe_profiler::write_json(path) {
                Ok(()) => println!("profiler json    : {path}"),
                Err(e) => eprintln!("error: cannot write profiler json '{path}': {e}"),
            }
        }
    }
}

/// Runs one mode: fresh world, trimesh, spawned characters, warmup and the measured loop.
fn run_mode(args: &Args, level: &LevelData, mode: Mode, dt: f32) -> Report {
    let mut world = RapierPhysicsWorld::new();
    let shape = ColliderShape::trimesh(level.verts.clone(), level.indices.clone());
    let t_build = Instant::now();
    let _terrain = match world.add_body(&BodyDesc::static_body(shape).with_material(0.9, 0.0)) {
        Ok(b) => b,
        Err(e) => fail(format!("trimesh body rejected: {e}")),
    };
    let build_ms = elapsed_ms(t_build);
    // One step so the broad-phase BVH sees the newly added terrain (see contract docs).
    world.step(dt);

    // --- Spawn characters on walkable cform surfaces ----------------------------------
    let mut spawn_rng = Rng(0x1234_5678_9ABC_DEF1);
    let mut spawns: Vec<Vec3> = Vec::with_capacity(args.bodies);
    let sep_schedule = [2.0f32, 1.2, 0.8, 0.0];
    'sep: for &sep in &sep_schedule {
        let probes = 60_000usize.max(args.bodies.saturating_mul(200));
        for _ in 0..probes {
            if spawns.len() >= args.bodies {
                break 'sep;
            }
            let vi = (spawn_rng.next_u64() % level.total_verts as u64) as usize;
            let v = level.raw_verts[vi];
            if !(v[0].is_finite() && v[1].is_finite() && v[2].is_finite()) {
                continue;
            }
            // Drop a ray from above the sampled vertex onto the collision surface.
            let origin = Vec3::new(v[0], v[1] + 2.0, v[2]);
            let hit = world.cast_ray(origin, Vec3::new(0.0, -1.0, 0.0), 30.0);
            if !hit.hit {
                continue;
            }
            if hit.normal.y < 0.7 {
                // Walkable slope: normal.y >= 0.7 ~ up to 45.6 degrees.
                continue;
            }
            let center = Vec3::new(
                hit.point.x,
                hit.point.y + CAPSULE_CENTER + 0.06,
                hit.point.z,
            );
            let head = world.cast_ray(
                center + Vec3::new(0.0, CAPSULE_CENTER - 0.15, 0.0),
                Vec3::new(0.0, 1.0, 0.0),
                0.6,
            );
            if head.hit {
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

    let want = args.bodies.min(spawns.len());
    let mut chars: Vec<Char> = Vec::with_capacity(want);
    // Plan 55 M1: no shared movement RNG — every character owns its stream
    // (seeded by its index), so single and batch mode consume identical random
    // numbers in identical order per character.
    for (i, pos) in spawns.iter().take(want).enumerate() {
        let mut desc = CharacterControllerDesc::human(*pos);
        desc.max_step_height = 0.35;
        desc.snap_to_ground = 0.25;
        desc.mode = mode.controller();
        match world.create_character(&desc) {
            Ok(id) => chars.push(Char {
                id,
                spawn: *pos,
                yaw: (i as f32) * 0.618_034 * std::f32::consts::TAU,
                speed: 3.2,
                fell: false,
                blocked_steps: 0,
                total_travel: 0.0,
                last_y: pos.y,
                fall_run: 0,
                fall_run_max: 0,
                fall_runs: 0,
                fall_ticks: 0,
                rng: Rng(0xDEAD_BEEF_CAFE_F00D
                    ^ (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
            }),
            Err(e) => eprintln!("warning: create_character {i} failed: {e}"),
        }
    }
    if chars.is_empty() {
        fail("no characters could be spawned (no walkable surface found)");
    }

    // --- Warmup: let characters settle on the surface ----------------------------------
    // Warmup is not measured: when metrics are collected the profiler is suspended for it,
    // so the table describes the measured loop only (the trimesh build above is already
    // recorded). Tracy-only mode has no table, so its timeline keeps the warmup spans.
    let saved_profile = gwe_profiler::mode();
    let suspend_profiler = saved_profile.collects_metrics();
    if suspend_profiler {
        gwe_profiler::set_mode(ProfileMode::Off);
    }
    for _ in 0..args.warmup {
        for ch in &mut chars {
            if ch.fell {
                continue;
            }
            let _ = world.move_character(ch.id, Vec3::ZERO, dt);
        }
        world.step(dt);
    }
    if suspend_profiler {
        gwe_profiler::set_mode(saved_profile);
    }
    for ch in &mut chars {
        ch.total_travel = 0.0;
        ch.blocked_steps = 0;
    }

    // --- Measured loop ------------------------------------------------------------------
    let mut ray_rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut total_ms = Vec::with_capacity(args.steps);
    let mut chars_ms = Vec::with_capacity(args.steps);
    let mut step_ms = Vec::with_capacity(args.steps);
    let mut rays_ms = Vec::with_capacity(args.steps);
    let mut eye_rays: u64 = 0;
    let mut eye_self_hits: u64 = 0;

    let mut grounded_count: u64 = 0;
    let mut char_samples: u64 = 0;
    let mut char_collisions: u64 = 0;
    let mut char_level_collisions: u64 = 0;
    let mut char_char_collisions: u64 = 0;
    let mut char_travel: f32 = 0.0;
    let mut blocked_events: u64 = 0;
    let mut move_errors: u64 = 0;
    let mut fell_events: u64 = 0;
    let mut ray_hits: u64 = 0;
    // Not-grounded samples split into "really falling" and "standing over a gap / probe
    // missed" (diagnostic for the lightweight controller quality).
    let mut ng_falling: u64 = 0;
    let mut ng_hover: u64 = 0;

    let fall_limit_y = level.aabb_min.y - 20.0;

    // Batch bookkeeping (reused every step).
    let mut requests: Vec<CharacterMoveRequest> = Vec::with_capacity(chars.len());
    let mut active: Vec<usize> = Vec::with_capacity(chars.len());

    for _step in 0..args.steps {
        let t_frame = Instant::now();
        // Umbrella zone of one simulated step; the adapter adds `phys/step`,
        // `phys/characters_batch`/`phys/character_move` and `phys/raycast` inside it.
        let step_zone = gwe_profiler::zone!("level_bench/step");

        // 1) Characters walk and steer around obstacles.
        let t0 = Instant::now();
        if mode.is_batch() {
            requests.clear();
            active.clear();
            for (i, ch) in chars.iter_mut().enumerate() {
                if ch.fell {
                    continue;
                }
                ch.yaw += wander_delta(&mut ch.rng);
                let vel = forward(ch.yaw) * ch.speed;
                requests.push(CharacterMoveRequest::new(ch.id, vel));
                active.push(i);
            }
            let outcomes = match world.move_characters_batch(&requests, dt) {
                Ok(o) => o,
                Err(e) => fail(format!("move_characters_batch: {e}")),
            };
            for (k, out) in outcomes.iter().enumerate() {
                let ch = &mut chars[active[k]];
                if let Some(err) = out.error {
                    let _ = err;
                    move_errors += 1;
                    close_open_fall(ch);
                    ch.fell = true;
                    fell_events += 1;
                    continue;
                }
                let horiz = Vec3::new(out.translation.x, 0.0, out.translation.z).length();
                ch.total_travel += horiz;
                char_travel += horiz;
                char_samples += 1;
                grounded_count += out.grounded as u64;
                char_collisions += out.collision_count as u64;
                for c in out.collisions() {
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
                    ch.yaw += blocked_turn(&mut ch.rng);
                }
                let pos = out.position;
                if !out.grounded {
                    ch.fall_run += 1;
                    ch.fall_ticks += 1;
                    if ch.last_y - pos.y > 0.002 {
                        ng_falling += 1;
                    } else {
                        ng_hover += 1;
                    }
                } else {
                    close_open_fall(ch);
                }
                ch.last_y = pos.y;
                if !pos.is_finite() || pos.y < fall_limit_y {
                    close_open_fall(ch);
                    ch.fell = true;
                    fell_events += 1;
                }
            }
        } else {
            for ch in &mut chars {
                if ch.fell {
                    continue;
                }
                // Gentle wander so paths are not perfectly straight.
                ch.yaw += wander_delta(&mut ch.rng);
                let vel = forward(ch.yaw) * ch.speed;
                let res = match world.move_character(ch.id, vel, dt) {
                    Ok(r) => r,
                    Err(_) => {
                        move_errors += 1;
                        close_open_fall(ch);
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
                    ch.yaw += blocked_turn(&mut ch.rng);
                }
                if let Some(pos) = world.character_position(ch.id) {
                    if !res.grounded {
                        ch.fall_run += 1;
                        ch.fall_ticks += 1;
                        if ch.last_y - pos.y > 0.002 {
                            ng_falling += 1;
                        } else {
                            ng_hover += 1;
                        }
                    } else {
                        close_open_fall(ch);
                    }
                    ch.last_y = pos.y;
                    if !pos.is_finite() || pos.y < fall_limit_y {
                        close_open_fall(ch);
                        ch.fell = true;
                        fell_events += 1;
                    }
                } else {
                    close_open_fall(ch);
                    ch.fell = true;
                    fell_events += 1;
                }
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
                    let ch = &chars[(ray_rng.next_u64() % chars.len() as u64) as usize];
                    let pos = world.character_position(ch.id).unwrap_or(ch.spawn);
                    // Plan 55 M1: the eye sits inside the own capsule (centre +
                    // 0.6 m; capsule half height 0.55 m). The owner collider is
                    // excluded so the ray never self-hits at distance 0.
                    let eye = Vec3::new(pos.x, pos.y + 0.6, pos.z);
                    let yaw = ch.yaw + ray_rng.range(-0.5, 0.5);
                    let pitch = ray_rng.range(-0.55, 0.15);
                    let cp = pitch.cos();
                    let dir = Vec3::new(yaw.sin() * cp, pitch.sin(), yaw.cos() * cp);
                    let res = world.cast_ray_excluding(eye, dir, 60.0, None, Some(ch.id));
                    eye_rays += 1;
                    if res.character == Some(ch.id) {
                        eye_self_hits += 1;
                    }
                    res
                }
                _ => {
                    let origin = Vec3::new(
                        ray_rng.range(level.aabb_min.x, level.aabb_max.x),
                        ray_rng.range(level.aabb_min.y, level.aabb_max.y),
                        ray_rng.range(level.aabb_min.z, level.aabb_max.z),
                    );
                    let dir = Vec3::new(
                        ray_rng.range(-0.5, 0.5),
                        -1.0,
                        ray_rng.range(-0.5, 0.5),
                    );
                    world.cast_ray(origin, dir, 150.0)
                }
            };
            if result.hit {
                ray_hits += 1;
            }
        }
        rays_ms.push(elapsed_ms(t2));

        let total_step_ms = elapsed_ms(t_frame);
        total_ms.push(total_step_ms);
        // Close the umbrella zone before the frame boundary so its record is flushed by
        // this frame; `plot` publishes the step time to a Tracy plot (no-op unless Tracy).
        drop(step_zone);
        gwe_profiler::plot("level_bench/step_ms", total_step_ms);
        gwe_profiler::frame_mark!();
    }

    // --- Aggregate ------------------------------------------------------------------------
    let total = stats(&mut total_ms);
    let chars_st = stats(&mut chars_ms);
    let step_st = stats(&mut step_ms);
    let rays_st = stats(&mut rays_ms);
    let ws_mb = mem_working_mb();
    let peak_mb = mem_peak_mb();
    let world_stats = world.stats();

    // Final character state classification.
    let mut finite_chars = 0usize;
    let mut fell_chars = 0usize;
    let mut valid_final = 0usize;
    let mut stuck_chars = 0usize;
    let mut avg_final_dist = 0.0f32;
    let mut avg_total_travel = 0.0f32;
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
            let inside = pos.x >= level.aabb[0] - 10.0
                && pos.x <= level.aabb[3] + 10.0
                && pos.y >= level.aabb[1] - 2.0
                && pos.y <= level.aabb[4] + 10.0
                && pos.z >= level.aabb[2] - 10.0
                && pos.z <= level.aabb[5] + 10.0;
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
    let steps = args.steps as f64;
    // Plan 55 M1: airborne episode accounting — closed episodes, total ticks
    // (closed + open), longest episode (closed or open) and the open episode.
    let mut fall_closed: u64 = 0;
    let mut fall_sum: u32 = 0;
    let mut fall_max: u32 = 0;
    let mut fall_open: u32 = 0;
    for ch in &chars {
        fall_closed += ch.fall_runs as u64;
        fall_sum += ch.fall_ticks;
        fall_max = fall_max.max(ch.fall_run_max).max(ch.fall_run);
        fall_open += ch.fall_run;
    }


    Report {
        mode: mode.label(),
        geometry_mode: level.geometry_mode,
        geometry_revision: level.geometry_revision,
        created: chars.len(),
        total,
        chars: chars_st,
        step: step_st,
        rays: rays_st,
        rays_per_sec,
        us_per_ray: if total_rays > 0 {
            total_ray_ms * 1e3 / total_rays as f64
        } else {
            0.0
        },
        grounded_pct: if char_samples > 0 {
            grounded_count as f64 / char_samples as f64 * 100.0
        } else {
            0.0
        },
        ng_falling_pct: if char_samples > 0 {
            ng_falling as f64 / char_samples as f64 * 100.0
        } else {
            0.0
        },
        ng_hover_pct: if char_samples > 0 {
            ng_hover as f64 / char_samples as f64 * 100.0
        } else {
            0.0
        },
        collisions_per_step: char_collisions as f64 / steps,
        level_collisions_per_step: char_level_collisions as f64 / steps,
        char_collisions_per_step: char_char_collisions as f64 / steps,
        travel_per_step: if char_samples > 0 {
            char_travel as f64 / char_samples as f64
        } else {
            0.0
        },
        moved_mps: if char_samples > 0 {
            char_travel as f64 / (dt as f64 * char_samples as f64)
        } else {
            0.0
        },
        blocked_per_step: blocked_events as f64 / steps,
        finite_chars,
        fell_chars,
        valid_final,
        stuck_chars,
        fall_runs: fall_closed,
        max_fall_run: fall_max,
        fall_open,
        fall_ticks_sum: fall_sum,
        eye_self_hits,
        eye_rays,
        blocked_char_steps: chars.iter().map(|c| c.blocked_steps).sum::<u64>(),
        move_errors,
        fell_events,
        avg_total_travel,
        avg_final_dist,
        ray_hits,
        total_rays,
        peak_mb,
        ws_mb,
        world_steps: world_stats.steps,
        colliders: world_stats.colliders,
        characters: world_stats.characters,
        build_ms,
    }
}

fn print_report(args: &Args, r: &Report) {
    let dt = 1.0 / args.hz;
    println!(
        "scenario         : mode={} geometry={} rev=0x{:016x} bodies={} (created {} capsules) rays/step={} steps={} hz={:.0} dt={:.5}s warmup={}",
        r.mode,
        r.geometry_mode,
        r.geometry_revision,
        args.bodies,
        r.created,
        args.rays,
        args.steps,
        args.hz,
        dt,
        args.warmup
    );
    println!(
        "world stats      : colliders={} characters={} steps={} trimesh_build={:.1} ms",
        r.colliders, r.characters, r.world_steps, r.build_ms
    );
    println!(
        "memory (MB WS)   : after_sim={} peak={}",
        fmt_mb(r.ws_mb),
        fmt_mb(r.peak_mb)
    );
    println!();
    println!("-- per-step timings (ms) --");
    println!(
        "total frame      : avg {:.3}  p95 {:.3}  max {:.3}  min {:.3}",
        r.total.avg, r.total.p95, r.total.max, r.total.min
    );
    println!(
        "  characters ({:>4}) : avg {:.3}  p95 {:.3}  max {:.3}   => {:.3} ms per 100 characters",
        r.created,
        r.chars.avg,
        r.chars.p95,
        r.chars.max,
        if r.created > 0 {
            r.chars.avg * 100.0 / r.created as f64
        } else {
            0.0
        }
    );
    println!(
        "  world.step     : avg {:.3}  p95 {:.3}  max {:.3}",
        r.step.avg, r.step.p95, r.step.max
    );
    println!(
        "  ray casts ({:>4}): avg {:.3}  p95 {:.3}  max {:.3}   => {:.0} rays/sec ({:.2} us/ray)",
        args.rays, r.rays.avg, r.rays.p95, r.rays.max, r.rays_per_sec, r.us_per_ray
    );
    println!();
    println!("-- scenario counters --");
    println!(
        "characters       : grounded={:.1}%  avg travel/step={:.3} m  collisions/step={:.2} (level={:.2} char={:.2})  moved={:.2} m/s  blocked_events/step={:.2}",
        r.grounded_pct,
        r.travel_per_step,
        r.collisions_per_step,
        r.level_collisions_per_step,
        r.char_collisions_per_step,
        r.moved_mps,
        r.blocked_per_step
    );
    println!(
        "grounded detail  : not_grounded_falling={:.1}%  not_grounded_over_gap={:.1}%  airborne_episodes={}  longest_airborne_ticks={}  open_airborne_ticks={}  airborne_ticks_sum={}",
        r.ng_falling_pct,
        r.ng_hover_pct,
        r.fall_runs,
        r.max_fall_run,
        r.fall_open,
        r.fall_ticks_sum
    );
    println!(
        "final state      : finite={} fell={} valid_final={} stuck(<1m travel)={} blocked_char_steps={} move_errors={} fell_events={}",
        r.finite_chars,
        r.fell_chars,
        r.valid_final,
        r.stuck_chars,
        r.blocked_char_steps,
        r.move_errors,
        r.fell_events
    );
    println!(
        "travel           : avg total travel={:.1} m  avg final dist from spawn={:.1} m  capsule_height={:.2} m",
        r.avg_total_travel,
        r.avg_final_dist,
        CharacterControllerDesc::human(Vec3::ZERO).total_height()
    );
    println!(
        "ray casts        : hits={} ({:.1}%) | eye_rays={} eye_self_hits={} (owner excluded, must be 0)",
        r.ray_hits,
        if r.total_rays > 0 {
            r.ray_hits as f64 / r.total_rays as f64 * 100.0
        } else {
            0.0
        },
        r.eye_rays,
        r.eye_self_hits
    );
}
fn print_table(args: &Args, reports: &[Report]) {
    println!();
    println!("=== comparison ({} steps, {} rays/step, hz={:.0}) ===", args.steps, args.rays, args.hz);
    println!(
        "{:<11} {:>5} {:>9} {:>9} {:>9} {:>8} {:>9} {:>9} {:>8} {:>10} {:>4} {:>5} {:>5} {:>7}",
        "mode", "npc", "ms/step", "ms/100npc", "chars", "w.step", "chars/100", "grounded%", "blocked", "coll/step", "fall", "stuck", "valid", "peakMB"
    );
    for r in reports {
        let per100 = |v: f64| {
            if r.created > 0 {
                v * 100.0 / r.created as f64
            } else {
                0.0
            }
        };
        println!(
            "{:<11} {:>5} {:>9.3} {:>9.3} {:>9.3} {:>8.3} {:>9.3} {:>9.1} {:>8.1} {:>10.2} {:>4} {:>5} {:>5} {:>7}",
            r.mode,
            r.created,
            r.total.avg,
            per100(r.total.avg),
            r.chars.avg,
            r.step.avg,
            per100(r.chars.avg),
            r.grounded_pct,
            r.blocked_per_step,
            r.collisions_per_step,
            r.fell_chars,
            r.stuck_chars,
            r.valid_final,
            fmt_mb(r.peak_mb)
        );
    }
    println!(
        "(coll/step counts every collision reported by the batch outcome; level/char split and blocked_events are in the per-mode detail blocks)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_assets_xray::{CformFace, GameMaterial};

    fn flat_world() -> RapierPhysicsWorld {
        let mut world = RapierPhysicsWorld::new();
        let verts = vec![
            Vec3::new(-8.0, 0.0, -8.0),
            Vec3::new(8.0, 0.0, -8.0),
            Vec3::new(8.0, 0.0, 8.0),
            Vec3::new(-8.0, 0.0, 8.0),
        ];
        let indices = vec![[0u32, 2, 1], [0, 3, 2]];
        world
            .add_body(&BodyDesc::static_body(ColliderShape::trimesh(verts, indices)))
            .expect("floor");
        world.step(1.0 / 60.0);
        world
    }

    fn test_char(i: usize, pos: Vec3, mode: ControllerMode) -> Option<Char> {
        let mut desc = CharacterControllerDesc::human(pos);
        desc.max_step_height = 0.35;
        desc.snap_to_ground = 0.25;
        desc.mode = mode;
        let mut world = flat_world();
        let id = world.create_character(&desc).ok()?;
        Some(Char {
            id,
            spawn: pos,
            yaw: (i as f32) * 0.618_034 * std::f32::consts::TAU,
            speed: 3.2,
            fell: false,
            blocked_steps: 0,
            total_travel: 0.0,
            last_y: pos.y,
            fall_run: 0,
            fall_run_max: 0,
            fall_runs: 0,
            fall_ticks: 0,
            rng: Rng(0xDEAD_BEEF_CAFE_F00D
                ^ (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
        })
    }

    /// Plan 55 M1: a 2-tick and a 3-tick fall give max 3 and sum 5; an open
    /// episode is counted in the sum and in the max.
    #[test]
    fn fall_episode_stats_max_and_sum_fixture() {
        assert_eq!(fall_episode_stats(&[2, 3], 0), (2, 5, 3));
        assert_eq!(fall_episode_stats(&[2, 3], 4), (2, 9, 4));
        assert_eq!(fall_episode_stats(&[2, 3], 1), (2, 6, 3));
        assert_eq!(fall_episode_stats(&[], 2), (0, 2, 2));
        assert_eq!(fall_episode_stats(&[5], 0), (1, 5, 5));
        assert_eq!(fall_episode_stats(&[], 0), (0, 0, 0));
    }

    /// Plan 55 M1: the eye ray starts inside the own capsule (centre + 0.6 m);
    /// without exclusion it self-hits, with exclusion it never hits the owner.
    #[test]
    fn eye_rays_exclude_owner_zero_self_hits() {
        let mut world = flat_world();
        let pos = Vec3::new(0.0, 0.96, 0.0);
        let mut desc = CharacterControllerDesc::human(pos);
        desc.mode = ControllerMode::Fast;
        let id = world.create_character(&desc).expect("character");
        world.step(1.0 / 60.0);
        let eye = Vec3::new(pos.x, pos.y + 0.6, pos.z);
        // Baseline: the raw ray starts inside the own capsule and hits the owner.
        let raw = world.cast_ray(eye, Vec3::new(0.0, -1.0, 0.0), 60.0);
        assert_eq!(raw.character, Some(id), "raw eye ray must self-hit the owner");
        // With the owner excluded no direction hits the owner.
        for k in 0..16 {
            let a = k as f32 * std::f32::consts::TAU / 16.0;
            for pitch in [-0.55f32, -0.2, 0.0, 0.15] {
                let cp = pitch.cos();
                let dir = Vec3::new(a.sin() * cp, pitch.sin(), a.cos() * cp);
                let res = world.cast_ray_excluding(eye, dir, 60.0, None, Some(id));
                assert_ne!(
                    res.character,
                    Some(id),
                    "excluded eye ray must not hit the owner (dir {dir:?})"
                );
            }
        }
    }

    /// Plan 55 M1: single and batch mode consume the same per-character RNG
    /// streams in the same order, so the runs stay identical.
    #[test]
    fn single_and_batch_same_results_on_same_tape() {
        let dt = 1.0 / 60.0;
        let make = |batch: bool| {
            let mut world = flat_world();
            let mut chars = Vec::new();
            for i in 0..6usize {
                let pos = Vec3::new(-4.0 + i as f32 * 1.6, 0.96, 0.0);
                let mut desc = CharacterControllerDesc::human(pos);
                desc.max_step_height = 0.35;
                desc.snap_to_ground = 0.25;
                desc.mode = ControllerMode::Fast;
                let id = world.create_character(&desc).expect("character");
                chars.push(Char {
                    id,
                    spawn: pos,
                    yaw: (i as f32) * 0.618_034 * std::f32::consts::TAU,
                    speed: 3.2,
                    fell: false,
                    blocked_steps: 0,
                    total_travel: 0.0,
                    last_y: pos.y,
                    fall_run: 0,
                    fall_run_max: 0,
                    fall_runs: 0,
                    fall_ticks: 0,
                    rng: Rng(0xDEAD_BEEF_CAFE_F00D
                        ^ (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
                });
            }
            let mut requests: Vec<CharacterMoveRequest> = Vec::new();
            for _ in 0..15 {
                if batch {
                    requests.clear();
                    for ch in &mut chars {
                        ch.yaw += wander_delta(&mut ch.rng);
                        let vel = forward(ch.yaw) * ch.speed;
                        requests.push(CharacterMoveRequest::new(ch.id, vel));
                    }
                    let outcomes = world.move_characters_batch(&requests, dt).expect("batch");
                    for (k, out) in outcomes.iter().enumerate() {
                        let ch = &mut chars[k];
                        let horiz =
                            Vec3::new(out.translation.x, 0.0, out.translation.z).length();
                        ch.total_travel += horiz;
                        if horiz < 0.35 * ch.speed * dt {
                            ch.yaw += blocked_turn(&mut ch.rng);
                        }
                    }
                } else {
                    for ch in &mut chars {
                        ch.yaw += wander_delta(&mut ch.rng);
                        let vel = forward(ch.yaw) * ch.speed;
                        let res = world.move_character(ch.id, vel, dt).expect("single");
                        let horiz = Vec3::new(res.translation.x, 0.0, res.translation.z).length();
                        ch.total_travel += horiz;
                        if horiz < 0.35 * ch.speed * dt {
                            ch.yaw += blocked_turn(&mut ch.rng);
                        }
                    }
                }
                world.step(dt);
            }
            let positions: Vec<Vec3> = chars
                .iter()
                .map(|c| world.character_position(c.id).unwrap_or(c.spawn))
                .collect();
            (chars, positions)
        };
        let (single_chars, single_pos) = make(false);
        let (batch_chars, batch_pos) = make(true);
        for i in 0..single_chars.len() {
            assert_eq!(single_chars[i].yaw, batch_chars[i].yaw, "char {i} yaw");
            assert_eq!(
                single_chars[i].total_travel, batch_chars[i].total_travel,
                "char {i} travel"
            );
            let d = single_pos[i] - batch_pos[i];
            assert!(
                d.length() < 1e-5,
                "char {i} position differs: {:?} vs {:?}",
                single_pos[i],
                batch_pos[i]
            );
        }
    }

    /// Plan 55 M1: the geometry modes differ exactly by the foliage faces the
    /// game loader removes; the raw mode keeps every face.
    #[test]
    fn geometry_modes_counts_on_synthetic_fixture() {
        // Floor quad (material 1) + vertical bush card quad (material 5).
        let vertices = vec![
            [-2.0, 0.0, -2.0],
            [2.0, 0.0, -2.0],
            [2.0, 0.0, 2.0],
            [-2.0, 0.0, 2.0],
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 2.0, 0.0],
            [0.0, 2.0, 0.0],
        ];
        let face = |v: [u32; 3], material: u16| CformFace {
            v,
            material,
            ..CformFace::default()
        };
        let faces = vec![
            face([0, 2, 1], 1),
            face([0, 3, 2], 1),
            face([4, 5, 6], 5),
            face([4, 6, 7], 5),
        ];
        let mesh = CformMesh {
            version: 4,
            declared_verts: vertices.len() as u32,
            declared_faces: faces.len() as u32,
            aabb: [-2.0, 0.0, -2.0, 2.0, 2.0, 2.0],
            vertices,
            faces,
            trailing_bytes: 0,
        };
        let gm = GameMaterials {
            materials: vec![
                GameMaterial {
                    id: 1,
                    name: "materials\\metal".to_owned(),
                    flags: 0,
                },
                GameMaterial {
                    id: 5,
                    name: "materials\\bush".to_owned(),
                    flags: 0,
                },
            ],
        };
        let raw = build_geometry(&mesh, GeometryMode::Raw, MaterialTable::Parsed(&gm), None)
            .expect("raw geometry");
        assert_eq!(raw.indices.len(), 4, "raw keeps every face");
        assert_eq!(raw.foliage_faces, 0);
        assert_eq!(raw.source, "raw");

        let game = build_geometry(&mesh, GeometryMode::Game, MaterialTable::Parsed(&gm), None)
            .expect("game geometry");
        assert_eq!(game.foliage_faces, 2, "bush card faces removed");
        assert_eq!(game.solid_faces, 2);
        assert_eq!(game.indices.len(), 2, "only the floor faces stay solid");
        assert_eq!(game.source, "table");
        assert_eq!(game.gamemtl, "parsed");
        assert_ne!(
            raw.revision, game.revision,
            "raw and game geometry have different revisions"
        );

        // Stride applies to the solid face list in the game mode.
        let limited =
            build_geometry(&mesh, GeometryMode::Game, MaterialTable::Parsed(&gm), Some(1))
                .expect("limited geometry");
        assert_eq!(limited.stride, 2);
        assert_eq!(limited.dropped_by_stride, 1);
        assert_eq!(limited.indices.len(), 1);

        // A table without foliage names keeps every face solid (no fallback).
        let plain = GameMaterials {
            materials: vec![GameMaterial {
                id: 5,
                name: "materials\\metal".to_owned(),
                flags: 0,
            }],
        };
        let no_foliage =
            build_geometry(&mesh, GeometryMode::Game, MaterialTable::Parsed(&plain), None)
                .expect("table-no-foliage geometry");
        assert_eq!(no_foliage.foliage_faces, 0);
        assert_eq!(no_foliage.indices.len(), 4);
        assert_eq!(no_foliage.source, "table-no-foliage");
    }

    /// Helper used only to keep the fixture builder above warning-free.
    #[allow(dead_code)]
    fn _unused_test_char() -> Option<Char> {
        test_char(0, Vec3::new(0.0, 0.96, 0.0), ControllerMode::Fast)
    }
}
