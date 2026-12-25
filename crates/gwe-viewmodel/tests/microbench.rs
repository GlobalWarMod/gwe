//! Microbenchmark + zero-allocation check for the hot path.
//!
//! Run with `--nocapture` to see the numbers:
//! `cargo test --release --offline -p gwe-viewmodel --test microbench -- --nocapture`.
//!
//! The test binary installs a counting global allocator, so the "no allocations
//! in the hot path" claim is checked, not assumed. Timings are wall-clock
//! (`Instant`) averages over many iterations; the numbers are recorded in
//! `docs/viewmodel.md`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use glam::{Mat4, Quat, Vec3};
use gwe_viewmodel::{
    aim_offset_to_center, AimBlend, AimCache, AimKey, AimParams, AimSlot, AimStatus, BoneTable,
    HudCamera, RotationMode, ScopeMount, ViewModelRig,
};

static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn allocs() -> usize {
    ALLOCS.load(Ordering::Relaxed)
}

struct Fixture {
    camera: HudCamera,
    rig: ViewModelRig,
    mount: ScopeMount,
    weapon: BoneTable,
    addon: BoneTable,
    params: AimParams,
}

fn fixture() -> Fixture {
    let camera = HudCamera::identity(60.0_f32.to_radians(), 16.0 / 9.0);
    let rig = ViewModelRig::new(Mat4::from_rotation_translation(
        Quat::from_euler(glam::EulerRot::YXZ, -0.06, 0.04, 0.03),
        Vec3::new(0.12, -0.10, -0.32),
    ))
    .with_correction(Vec3::new(0.004, -0.003, 0.002), Vec3::new(0.01, -0.015, 0.02))
    .with_base_rot(Vec3::new(0.02, -0.01, 0.005))
    .with_parent_bone("slot_1");
    let mount = ScopeMount::new()
        .with_addon_pos(Mat4::from_rotation_translation(
            Quat::from_rotation_y(0.03),
            Vec3::new(0.0, 0.018, -0.045),
        ))
        .with_aim_z_rot(0.12);
    let weapon = BoneTable::from_pairs([
        ("wpn_body", Mat4::IDENTITY),
        (
            "slot_1",
            Mat4::from_rotation_translation(Quat::from_rotation_x(0.1), Vec3::new(0.0, 0.02, -0.04)),
        ),
    ]);
    let addon = BoneTable::from_pairs([
        ("wpn_scope", Mat4::from_translation(Vec3::new(0.02, 0.09, 0.04))),
        ("wpn_scope_2", Mat4::from_translation(Vec3::new(0.02, 0.11, 0.06))),
        ("dot", Mat4::from_translation(Vec3::new(0.02, 0.07, -0.02))),
    ]);
    Fixture {
        camera,
        rig,
        mount,
        weapon,
        addon,
        params: AimParams::default(),
    }
}

/// Single test entry point: the allocation check and the timing benchmark share
/// the process-wide allocation counter, so they must not run in parallel.
#[test]
fn hot_path_allocations_and_solve_time() {
    hot_path_does_not_allocate();
    microbench_solve_time();
}

fn hot_path_does_not_allocate() {
    let f = fixture();
    // Warm up (nothing in the fixture allocates, but be explicit).
    let aim = aim_offset_to_center(
        &f.camera,
        &f.rig,
        &f.mount,
        &f.weapon,
        &f.addon,
        &f.params,
    );
    assert_eq!(aim.status, AimStatus::Solved);

    // 1. Direct solve loop (parent bone + correction + aim rotation: the full chain).
    let before = allocs();
    let mut sink = 0.0_f32;
    for _ in 0..1_000 {
        let aim = aim_offset_to_center(
            black_box(&f.camera),
            black_box(&f.rig),
            black_box(&f.mount),
            black_box(&f.weapon),
            black_box(&f.addon),
            black_box(&f.params),
        );
        sink += aim.applied_ndc.length();
    }
    let solve_allocs = allocs() - before;
    assert_eq!(solve_allocs, 0, "solve() allocated {solve_allocs} times");
    assert!(sink.is_finite());

    // 2. All slots / rotation modes (still allocation-free).
    let before = allocs();
    for slot in [AimSlot::Primary, AimSlot::Secondary, AimSlot::Laser] {
        for mode in [RotationMode::Off, RotationMode::Exact, RotationMode::Compensated] {
            let params = AimParams {
                slot,
                rotation_mode: mode,
                ..f.params
            };
            let aim = aim_offset_to_center(
                &f.camera,
                &f.rig,
                &f.mount,
                &f.weapon,
                &f.addon,
                &params,
            );
            assert_eq!(aim.status, AimStatus::Solved);
        }
    }
    let variant_allocs = allocs() - before;
    assert_eq!(variant_allocs, 0, "variants allocated {variant_allocs} times");

    // 3. Cache hit path: key construction + comparison only.
    let key = AimKey::new(7, 3, 1, &f.camera, &f.params);
    let mut cache = AimCache::new();
    cache.get_or_solve(key, || {
        aim_offset_to_center(&f.camera, &f.rig, &f.mount, &f.weapon, &f.addon, &f.params)
    });
    let before = allocs();
    for _ in 0..10_000 {
        let hit = cache.get_or_solve(black_box(key), || unreachable!("cache miss"));
        sink += hit.applied_ndc.length();
    }
    let cache_allocs = allocs() - before;
    assert_eq!(cache_allocs, 0, "cache hit allocated {cache_allocs} times");
    assert_eq!(cache.stats().solves, 1);
    assert_eq!(cache.stats().hits, 10_000);
    assert!(sink.is_finite());

    // 4. Disabled path: the aim blend gate is a plain boolean check.
    let mut blend = AimBlend::new(AimBlend::DEFAULT_AIM_SPEED);
    let before = allocs();
    let mut active = 0u32;
    for _ in 0..10_000 {
        let w = blend.update(0.016, false);
        if blend.is_active() {
            active += 1;
        }
        black_box(w);
    }
    let blend_allocs = allocs() - before;
    assert_eq!(blend_allocs, 0, "blend allocated {blend_allocs} times");
    assert_eq!(active, 0, "hip path must be inactive");
    println!("allocations: solve=0 variants=0 cache_hit=0 blend=0 (verified)");
}

fn microbench_solve_time() {
    let f = fixture();
    let iterations: u32 = 200_000;

    // Warm up.
    for _ in 0..1_000 {
        black_box(aim_offset_to_center(
            &f.camera,
            &f.rig,
            &f.mount,
            &f.weapon,
            &f.addon,
            &f.params,
        ));
    }

    // Full chain: parent bone + correction + aim rotation (two chain evaluations).
    let start = Instant::now();
    let mut sink = 0.0_f32;
    for _ in 0..iterations {
        let aim = aim_offset_to_center(
            black_box(&f.camera),
            black_box(&f.rig),
            black_box(&f.mount),
            black_box(&f.weapon),
            black_box(&f.addon),
            black_box(&f.params),
        );
        sink += aim.offset.x;
    }
    let full = start.elapsed();
    assert!(sink.is_finite());
    let full_ns = full.as_nanos() as f64 / f64::from(iterations);

    // Minimal chain: no parent bone, no rotation, no correction.
    let rig_min = ViewModelRig::new(f.rig.item_root);
    let mount_min = ScopeMount::new();
    let params_min = AimParams::default().with_rotation_mode(RotationMode::Off);
    for _ in 0..1_000 {
        black_box(aim_offset_to_center(
            &f.camera,
            &rig_min,
            &mount_min,
            &f.weapon,
            &f.addon,
            &params_min,
        ));
    }
    let start = Instant::now();
    for _ in 0..iterations {
        let aim = aim_offset_to_center(
            black_box(&f.camera),
            black_box(&rig_min),
            black_box(&mount_min),
            black_box(&f.weapon),
            black_box(&f.addon),
            black_box(&params_min),
        );
        sink += aim.offset.x;
    }
    let minimal = start.elapsed();
    let minimal_ns = minimal.as_nanos() as f64 / f64::from(iterations);
    assert!(sink.is_finite());

    // Cache hit path: key + comparison (what an unchanged frame costs).
    let key = AimKey::new(7, 3, 1, &f.camera, &f.params);
    let mut cache = AimCache::new();
    cache.get_or_solve(key, || {
        aim_offset_to_center(&f.camera, &f.rig, &f.mount, &f.weapon, &f.addon, &f.params)
    });
    let hits: u32 = 2_000_000;
    let start = Instant::now();
    for _ in 0..hits {
        let aim = cache.get_or_solve(black_box(key), || unreachable!());
        sink += aim.offset.x;
    }
    let hit = start.elapsed();
    let hit_ns = hit.as_nanos() as f64 / f64::from(hits);
    assert!(sink.is_finite());

    // Key construction + comparison without the closure call (a fresh key per frame).
    let start = Instant::now();
    for _ in 0..hits {
        let k = AimKey::new(
            black_box(7),
            black_box(3),
            black_box(1),
            black_box(&f.camera),
            black_box(&f.params),
        );
        black_box(k);
    }
    let key_build = start.elapsed();
    let key_ns = key_build.as_nanos() as f64 / f64::from(hits);

    // Disabled (hip) path: one blend update + boolean gate.
    let mut blend = AimBlend::new(AimBlend::DEFAULT_AIM_SPEED);
    let start = Instant::now();
    for _ in 0..hits {
        let w = blend.update(0.016, black_box(false));
        if black_box(blend.is_active()) {
            unreachable!("hip path must stay inactive");
        }
        sink += w;
    }
    let hip = start.elapsed();
    let hip_ns = hip.as_nanos() as f64 / f64::from(hits);
    assert!(sink.is_finite());

    println!("microbench ({} iterations per solve variant):", iterations);
    println!("  solve, full chain (parent bone + correction + aim rotation): {full_ns:.1} ns/solve");
    println!("  solve, minimal chain (no parent bone/rotation/correction):   {minimal_ns:.1} ns/solve");
    println!("  cache hit (get_or_solve, unchanged key):                     {hit_ns:.2} ns/check");
    println!("  AimKey::new (per-frame key build):                           {key_ns:.2} ns/key");
    println!("  disabled/hip path (AimBlend::update + is_active):            {hip_ns:.2} ns/frame");
    println!(
        "  per-frame budget at 60 fps: full solve = {:.4}% of a frame",
        full_ns * 60.0 / 1e7
    );

    // Sanity ceilings: catch catastrophic regressions only (generous, machine-independent).
    assert!(full_ns < 50_000.0, "full solve is unexpectedly slow: {full_ns} ns");
    assert!(hit_ns < 5_000.0, "cache hit is unexpectedly slow: {hit_ns} ns");
}
