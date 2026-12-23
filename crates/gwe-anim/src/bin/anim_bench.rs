//! `anim_bench` — benchmark of the GWE skeletal animation pipeline on real
//! GlobalWar assets (OGF skeleton + OMF/embedded motions).
//!
//! Usage:
//! `anim_bench [--root <path>] [--ogf <rel path>] [--omf <rel path>] [--bodies N] [--ticks N] [--threads N] [--dt <sec>]`
//!
//! Every tick samples the chosen clips (primary + cross-fade), blends them and
//! builds the skinning matrices of N actors; the per-tick wall time is
//! collected and reported as average / p95 / max, for 1 thread and for the
//! requested number of `rayon` threads (to show the scaling).

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use glam::Mat4;
use gwe_anim::{sample_skinning_batch, ActorAnim, AnimationClip, Skeleton};
use gwe_assets::AssetRoot;
use gwe_assets_xray::ogf::OgfFile;
use gwe_assets_xray::omf::OmfFile;

const DEFAULT_ROOT: &str = r"D:\Games\GlobalWarRust";
const DEFAULT_OGF: &str = "meshes/actors/stalker_hero/stalker_hero_1.ogf";

const USAGE: &str = "usage: anim_bench [options]

  --root <path>    game root containing gamedata/ (default: D:\\Games\\GlobalWarRust)
  --ogf <path>     OGF visual with a skeleton, relative to the root
                   (default: meshes/actors/stalker_hero/stalker_hero_1.ogf)
  --omf <path>     .omf motion file, relative to the root; when omitted the
                   motion refs of the OGF (or its embedded S_MOTIONS) are used
  --bodies <n>     number of animated actors (default: 200)
  --ticks <n>      number of simulated ticks (default: 300)
  --threads <n>    rayon threads for the measured run (default: all cores)
  --dt <sec>       time step of a tick, seconds (default: 1/60)
  --help           show this help
";

struct Args {
    root: PathBuf,
    ogf: String,
    omf: Option<String>,
    bodies: usize,
    ticks: usize,
    threads: usize,
    dt: f32,
}

fn parse_args() -> Result<Option<Args>, String> {
    let mut root = DEFAULT_ROOT.to_owned();
    let mut ogf = DEFAULT_OGF.to_owned();
    let mut omf: Option<String> = None;
    let mut bodies = 200usize;
    let mut ticks = 300usize;
    let mut threads = 0usize;
    let mut dt = 1.0f32 / 60.0;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let (key, inline) = match arg.split_once('=') {
            Some((k, v)) => (k.to_owned(), Some(v.to_owned())),
            None => (arg.clone(), None),
        };
        let mut next_value = |key: &str| -> Result<String, String> {
            match inline.clone() {
                Some(v) => Ok(v),
                None => it.next().ok_or_else(|| format!("{key} requires a value")),
            }
        };
        match key.as_str() {
            "--help" | "-h" => return Ok(None),
            "--root" => root = next_value(&key)?,
            "--ogf" => ogf = next_value(&key)?,
            "--omf" => omf = Some(next_value(&key)?),
            "--bodies" => bodies = next_value(&key)?.parse().map_err(|_| "bad --bodies value".to_owned())?,
            "--ticks" => ticks = next_value(&key)?.parse().map_err(|_| "bad --ticks value".to_owned())?,
            "--threads" => threads = next_value(&key)?.parse().map_err(|_| "bad --threads value".to_owned())?,
            "--dt" => dt = next_value(&key)?.parse().map_err(|_| "bad --dt value".to_owned())?,
            other => return Err(format!("unknown option '{other}'")),
        }
    }
    Ok(Some(Args {
        root: PathBuf::from(root),
        ogf,
        omf,
        bodies: bodies.max(1),
        ticks: ticks.max(1),
        threads,
        dt,
    }))
}

/// Normalize a root-relative asset path (`\` -> `/`, no leading slash).
fn asset_path(p: &str) -> String {
    p.replace('\\', "/").trim_start_matches('/').to_owned()
}

fn load_skeleton(root: &AssetRoot, ogf_path: &str) -> Result<(OgfFile, Skeleton), String> {
    let data = root
        .read(ogf_path)
        .map_err(|e| format!("read {ogf_path}: {e}"))?;
    let ogf = OgfFile::parse(&data).map_err(|e| format!("parse {ogf_path}: {e}"))?;
    let skeleton = Skeleton::from_ogf(&ogf).map_err(|e| format!("skeleton {ogf_path}: {e}"))?;
    Ok((ogf, skeleton))
}

/// Load the clips of `--omf`, the OGF motion refs, or the embedded motions.
fn load_clips(
    args: &Args,
    root: &AssetRoot,
    ogf: &OgfFile,
    skeleton: &mut Skeleton,
) -> Result<(String, Vec<AnimationClip>), String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(omf) = &args.omf {
        let p = asset_path(omf);
        candidates.push(if p.to_ascii_lowercase().ends_with(".omf") {
            p
        } else {
            format!("{p}.omf")
        });
    } else {
        for r in &ogf.motion_refs {
            let mut p = format!("meshes/{}", asset_path(r));
            if !p.to_ascii_lowercase().ends_with(".omf") {
                p.push_str(".omf");
            }
            candidates.push(p);
        }
    }
    let mut tried: Vec<String> = Vec::new();
    for p in &candidates {
        if !root.exists(p) {
            tried.push(format!("{p}: missing"));
            continue;
        }
        let data = match root.read(p) {
            Ok(d) => d,
            Err(e) => {
                tried.push(format!("{p}: {e}"));
                continue;
            }
        };
        let omf = match OmfFile::parse(&data) {
            Ok(o) => o,
            Err(e) => {
                tried.push(format!("{p}: {e}"));
                continue;
            }
        };
        // The motion file carries its own `S_SMPARAMS`: its bone slots are the
        // slot order of the key channels.
        if let Some(sp) = &omf.smparams {
            skeleton.apply_smparams(sp);
        }
        match AnimationClip::from_omf(&omf, skeleton) {
            Ok(clips) if !clips.is_empty() => return Ok((p.clone(), clips)),
            Ok(_) => tried.push(format!("{p}: no usable motion")),
            Err(e) => tried.push(format!("{p}: {e}")),
        }
    }
    if args.omf.is_none() {
        if let Some(set) = &ogf.motions {
            let defs = ogf.smparams.as_ref().map(|s| s.motion_defs.as_slice());
            if let Ok(clips) = AnimationClip::from_motion_set(set, skeleton, defs) {
                if !clips.is_empty() {
                    return Ok((format!("{} (embedded S_MOTIONS)", args.ogf), clips));
                }
            }
        }
    }
    Err(format!(
        "no usable motion source found (tried: {})",
        if tried.is_empty() {
            "none".to_owned()
        } else {
            tried.join("; ")
        }
    ))
}

/// Pick the two clips to animate: cycle clips with a reasonable length,
/// excluding the `$editor` helper motion, in name order.
fn pick_clips(clips: &[AnimationClip]) -> Option<(usize, usize)> {
    let mut idx: Vec<usize> = (0..clips.len())
        .filter(|&i| {
            let c = &clips[i];
            !c.is_fx && !c.name.starts_with('$') && c.duration >= 0.3 && c.track_count() > 0
        })
        .collect();
    idx.sort_by(|&a, &b| clips[a].name.cmp(&clips[b].name).then(a.cmp(&b)));
    match idx.len() {
        0 => None,
        1 => Some((idx[0], idx[0])),
        _ => Some((idx[0], idx[1])),
    }
}

struct TickStats {
    samples_ms: Vec<f64>,
}

impl TickStats {
    fn total_ms(&self) -> f64 {
        self.samples_ms.iter().sum()
    }
    fn avg_ms(&self) -> f64 {
        self.total_ms() / self.samples_ms.len().max(1) as f64
    }
    fn p95_ms(&self) -> f64 {
        let mut s = self.samples_ms.clone();
        s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        if s.is_empty() {
            return 0.0;
        }
        let idx = ((s.len() as f64 * 0.95).ceil() as usize)
            .saturating_sub(1)
            .min(s.len() - 1);
        s[idx]
    }
    fn max_ms(&self) -> f64 {
        self.samples_ms.iter().copied().fold(0.0f64, f64::max)
    }
}

/// Run `ticks` ticks of `bodies` actors on the ambient rayon pool.
fn run_ticks(
    skeleton: &Skeleton,
    clip_a: &AnimationClip,
    clip_b: &AnimationClip,
    bodies: usize,
    ticks: usize,
    dt: f32,
) -> TickStats {
    let bones = skeleton.bone_count();
    let mut out: Vec<Vec<Mat4>> = (0..bodies).map(|_| vec![Mat4::IDENTITY; bones]).collect();
    let mut actors: Vec<ActorAnim<'_>> = Vec::with_capacity(bodies);
    let phases: Vec<(f32, f32, f32)> = (0..bodies)
        .map(|i| {
            let f = i as f32;
            (f * 0.137, f * 0.211, f * 0.37)
        })
        .collect();
    let mut samples_ms = Vec::with_capacity(ticks);
    let mut time = 0.0f32;
    for _ in 0..ticks {
        let start = Instant::now();
        actors.clear();
        for &(phase_a, phase_b, phase_f) in &phases {
            actors.push(ActorAnim {
                skeleton,
                clip: clip_a,
                time: time + phase_a,
                fade_clip: Some(clip_b),
                fade_time: time * 1.1 + phase_b,
                // A cross-fade weight that moves every tick, like a real blend.
                fade: 0.5 + 0.5 * (time * 3.0 + phase_f).sin(),
            });
        }
        sample_skinning_batch(&actors, &mut out);
        samples_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        time += dt;
    }
    TickStats { samples_ms }
}

fn bench_with_threads(
    threads: usize,
    skeleton: &Skeleton,
    clip_a: &AnimationClip,
    clip_b: &AnimationClip,
    bodies: usize,
    ticks: usize,
    dt: f32,
) -> Result<TickStats, String> {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("anim-bench-{i}"))
        .build()
        .map_err(|e| format!("rayon pool ({threads} threads): {e}"))?;
    Ok(pool.install(|| run_ticks(skeleton, clip_a, clip_b, bodies, ticks, dt)))
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(Some(a)) => a,
        Ok(None) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("error: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<(), String> {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let threads = if args.threads == 0 { cores } else { args.threads };
    let root = AssetRoot::open(&args.root).map_err(|e| format!("open {}: {e}", args.root.display()))?;
    let ogf_path = asset_path(&args.ogf);
    let (ogf, mut skeleton) = load_skeleton(&root, &ogf_path)?;
    let (source, clips) = load_clips(&args, &root, &ogf, &mut skeleton)?;

    println!("=== GWE anim_bench ===");
    println!("root:        {}", root.root_path().display());
    println!("cpu threads: {cores}, bench threads: {threads}");
    println!(
        "ogf:         {ogf_path} ({}, {} bones, bind pose: {:?}{})",
        gwe_assets_xray::ogf::mt_type_name(ogf.header.vtype),
        skeleton.bone_count(),
        skeleton.bind_source(),
        if skeleton.warnings().is_empty() {
            String::new()
        } else {
            format!(", {} warnings", skeleton.warnings().len())
        }
    );
    println!(
        "skeleton:    root='{}', slots mapped: {}/{}",
        skeleton.root().map_or("?", |i| skeleton.bone_name(i)),
        skeleton.slot_to_bone().iter().filter(|s| s.is_some()).count(),
        skeleton.slot_to_bone().len()
    );
    println!("motions:     {source} ({} clips)", clips.len());
    let (ia, ib) = pick_clips(&clips)
        .ok_or_else(|| "no cycle clip with duration >= 0.3 s in the motion source".to_owned())?;
    let (clip_a, clip_b) = (&clips[ia], &clips[ib]);
    for (label, c) in [("clip A", clip_a), ("clip B", clip_b)] {
        println!(
            "  {label}: '{}' duration={:.3}s key_len={} tracks={} animated_translation={} keys={} wrap={:?}",
            c.name,
            c.duration,
            c.key_len,
            c.track_count(),
            c.animated_translation_tracks(),
            c.key_count(),
            c.wrap()
        );
    }
    println!(
        "bench:       {} bodies x {} ticks, dt={:.5}s, {} bones, sample + fade + skinning per body-tick",
        args.bodies,
        args.ticks,
        args.dt,
        skeleton.bone_count()
    );

    // Warm up the thread-local pose scratch and the caches.
    bench_with_threads(threads, &skeleton, clip_a, clip_b, args.bodies.min(16), 4, args.dt)?;

    println!();
    println!(
        "{:>7}  {:>11}  {:>11}  {:>11}  {:>11}  {:>12}  {:>8}",
        "threads", "avg ms/tick", "p95 ms/tick", "max ms/tick", "total ms", "us/body-tick", "speedup"
    );
    let mut thread_list: Vec<usize> = vec![1];
    for t in [2usize, 4, 8, threads] {
        if t > 1 && t <= cores.max(threads) && !thread_list.contains(&t) {
            thread_list.push(t);
        }
    }
    thread_list.sort_unstable();
    let mut single_avg = 0.0f64;
    for t in thread_list {
        let stats = bench_with_threads(t, &skeleton, clip_a, clip_b, args.bodies, args.ticks, args.dt)?;
        let avg = stats.avg_ms();
        if t == 1 {
            single_avg = avg;
        }
        let speedup = if avg > 0.0 { single_avg / avg } else { 1.0 };
        let per_body_us = avg * 1000.0 / args.bodies as f64;
        println!(
            "{:>7}  {:>11.4}  {:>11.4}  {:>11.4}  {:>11.2}  {:>12.2}  {:>7.2}x",
            t,
            avg,
            stats.p95_ms(),
            stats.max_ms(),
            stats.total_ms(),
            per_body_us,
            if t == 1 { 1.0 } else { speedup }
        );
    }
    Ok(())
}
