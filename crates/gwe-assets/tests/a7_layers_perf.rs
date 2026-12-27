//! Perf harness of plan 82 §3 A7 (layered VFS lookup path).
//!
//! Run with `cargo test -p gwe-assets --release --test a7_layers_perf -- --ignored --nocapture`.
//! It measures 1/16/256 mounted layers for: the first (cold) search of an
//! absent path, a repeated search of the same absent path, the search right
//! after a new package was mounted (generation bump) and the same for a path
//! that exists only in the base layer.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use gwe_assets::{AssetRoot, Vfs};

static NEXT: AtomicU64 = AtomicU64::new(1);

const MISS: &str = "configs/not_installed_pack.ltx";
const HIT: &str = "scripts/shared.lua";

struct Fixture {
    workdir: PathBuf,
    addons: Vec<PathBuf>,
    extra: PathBuf,
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn fixture(layers: usize) -> Fixture {
    let workdir = std::env::temp_dir().join(format!(
        "gwe_a7_layers_perf_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&workdir);
    let gamedata = workdir.join("gamedata");
    write(&gamedata.join("configs/system.ltx"), "base-system");
    write(&gamedata.join("scripts/shared.lua"), "base-script");
    let mut addons = Vec::new();
    for i in 1..layers {
        let dir = workdir.join(format!("addon_{i}"));
        write(&dir.join(format!("configs/a{i}.ltx")), "addon");
        write(&dir.join(format!("textures/t{i}.dds")), "addon");
        addons.push(dir);
    }
    let extra = workdir.join("extra_pack");
    write(&extra.join("configs/extra.ltx"), "extra");
    Fixture {
        workdir,
        addons,
        extra,
    }
}

fn build_vfs(fx: &Fixture) -> Vfs {
    let vfs = Vfs::from_root(AssetRoot::open(fx.workdir.join("gamedata")).unwrap());
    for (i, dir) in fx.addons.iter().enumerate() {
        vfs.mount_addon(&format!("a{i}"), dir, (i + 1) as u32, 0)
            .unwrap();
    }
    vfs
}

/// avg/median over `runs` samples, milliseconds per call.
fn stats(mut samples: Vec<f64>) -> (f64, f64) {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let avg = samples.iter().sum::<f64>() / samples.len() as f64;
    (avg, samples[samples.len() / 2])
}

/// One lookup per sample (VFS rebuilt outside of the timed section); returns
/// (avg, median) milliseconds and the observed `exists` result.
fn cold_lookup(fx: &Fixture, path: &str, runs: usize) -> (f64, f64, bool) {
    let mut samples = Vec::with_capacity(runs);
    let mut found = false;
    for _ in 0..runs {
        let vfs = build_vfs(fx);
        let start = Instant::now();
        found = vfs.exists(path);
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    let (avg, med) = stats(samples);
    (avg, med, found)
}

/// Repeated lookup of the same path; the first (cold) lookup is untimed.
fn repeated_lookup(fx: &Fixture, path: &str, runs: usize, iters: usize) -> (f64, f64) {
    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        let vfs = build_vfs(fx);
        let _ = vfs.exists(path);
        let start = Instant::now();
        for _ in 0..iters {
            let _ = vfs.exists(path);
        }
        samples.push(start.elapsed().as_secs_f64() * 1000.0 / iters as f64);
    }
    stats(samples)
}

/// Cold lookup after a new package was mounted (generation bump, so any cache
/// of the previous generation must not answer).
fn lookup_after_new_package(fx: &Fixture, path: &str, runs: usize) -> (f64, f64) {
    let mut samples = Vec::with_capacity(runs);
    for _ in 0..runs {
        let vfs = build_vfs(fx);
        let _ = vfs.exists(path);
        vfs.mount_addon("extra_pack", &fx.extra, 10_000, 0).unwrap();
        let start = Instant::now();
        let found = vfs.exists(path);
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
        assert!(!found, "the measured miss path must not exist");
    }
    stats(samples)
}

#[test]
#[ignore = "plan 82 A7 perf harness: run with --release -- --ignored --nocapture"]
fn a7_layers_perf() {
    let runs = 7;
    for layers in [1usize, 16, 256] {
        let fx = fixture(layers);
        let (cold_miss_avg, cold_miss_med, miss_found) = cold_lookup(&fx, MISS, runs);
        assert!(!miss_found, "the measured miss path must not exist");
        let (repeat_miss_avg, repeat_miss_med) = repeated_lookup(&fx, MISS, runs, 200);
        let (after_pkg_avg, after_pkg_med) = lookup_after_new_package(&fx, MISS, runs);
        let (cold_hit_avg, cold_hit_med, hit_found) = cold_lookup(&fx, HIT, runs);
        assert!(hit_found, "the measured hit path must exist in the base layer");
        let (repeat_hit_avg, repeat_hit_med) = repeated_lookup(&fx, HIT, runs, 200);
        println!(
            "a7 layers/{layers}: miss cold avg={cold_miss_avg:.4} med={cold_miss_med:.4} ms | \
             miss repeat avg={repeat_miss_avg:.4} med={repeat_miss_med:.4} ms | \
             miss after-new-package avg={after_pkg_avg:.4} med={after_pkg_med:.4} ms | \
             hit cold avg={cold_hit_avg:.4} med={cold_hit_med:.4} ms | \
             hit repeat avg={repeat_hit_avg:.4} med={repeat_hit_med:.4} ms"
        );
        let _ = fs::remove_dir_all(&fx.workdir);
    }
}
