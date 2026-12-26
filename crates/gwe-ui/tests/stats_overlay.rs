//! Unit + tree tests for the statistics / FPS overlay
//! (`gwe_ui::stats_overlay`): ring / percentile math, EMA smoothing, hitch
//! counters, per-mode formatting and retained-layout geometry.
//! Uses the built-in `DroidSans.ttf` fixture for text measurement.

use gwe_ui::stats_overlay::{
    build_stats_overlay, fps_color, window_stats, FrameSample, OverlayMode, StatsLineKind,
    StatsOverlay, WindowStats, MAX_GPU_PASSES, STATS_RING_LEN, STATS_SPARK_LEN,
    STATS_TEXT_REFRESH_SECS,
};
use gwe_ui::*;

const FONT_BYTES: &[u8] = include_bytes!("fixtures/DroidSans.ttf");
const SPARK_BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
const FPS_GOOD: Color = Color::from_rgba8(130, 220, 140, 255);
const FPS_WARN: Color = Color::from_rgba8(224, 176, 64, 255);
const FPS_BAD: Color = Color::from_rgba8(238, 110, 110, 255);
const TEXT_MUTED: Color = Color::from_rgba8(148, 156, 170, 255);

fn test_theme() -> Theme {
    let mut t = Theme::default();
    t.tokens.font_family = "DroidSans".to_string();
    t
}

fn test_shaper() -> TextShaper {
    let mut book = FontBook::new();
    book.add("DroidSans", FONT_BYTES.to_vec());
    TextShaper::new(book)
}

fn sample_at(index: u64, frame_ms: f32) -> FrameSample {
    FrameSample {
        frame_index: index,
        frame_ms,
        ..FrameSample::default()
    }
}

fn rich_sample() -> FrameSample {
    let mut s = FrameSample {
        frame_index: 123_456,
        frame_ms: 2.4,
        cpu_ms: 1.55,
        encode_ms: 0.44,
        submit_ms: 0.31,
        gpu_ms: 1.17,
        present_ms: 0.2,
        draw_calls: 4254,
        ui_draw_calls: 120,
        views: 1,
        sim_tick_ms: 1.28,
        sim_ticks_per_s: 60.0,
        sim_ratio: 1.0,
        sim_agents: 1000,
        npcs_rendered: 30,
        visible_visuals: 7905,
        total_visuals: 12050,
        batches: 988,
        triangles: 4_100_000,
        details_instances: 6200,
        process_rss_mb: 559.0,
        process_private_mb: 1371.0,
        process_peak_mb: 1900.0,
        process_cpu_pct: 37.0,
        threads: 24,
        gpu_alloc_mb: 612.0,
        gpu_alloc_blocks: 1234,
        gpu_budget_mb: 12288.0,
        textures_mb: 362.0,
        geometry_mb: 235.0,
        ..FrameSample::default()
    };
    s.push_pass("Shadow", 0.32);
    s.push_pass("GBuffer", 0.22);
    s.push_pass("Lighting", 0.02);
    s.push_pass("Sky", 0.01);
    s.push_pass("Transparent", 0.01);
    s.push_pass("Water", 0.01);
    s.push_pass("Composite", 0.01);
    s.push_pass("UI", 0.05);
    s.push_pass("Present", 0.01);
    s
}

fn detailed_overlay() -> StatsOverlay {
    let mut overlay = StatsOverlay::with_mode(OverlayMode::Detailed);
    for i in 0..240 {
        overlay.sample(&rich_sample(), 100.0 + i as f64 / 60.0);
    }
    overlay
}

fn joined(overlay: &StatsOverlay) -> String {
    overlay.lines().join("\n")
}

// ---- mode parsing / cycle ------------------------------------------------

#[test]
fn overlay_mode_parse_and_names() {
    for (text, mode) in [
        ("off", OverlayMode::Off),
        ("OFF", OverlayMode::Off),
        (" 0 ", OverlayMode::Off),
        ("1", OverlayMode::Compact),
        ("Compact", OverlayMode::Compact),
        ("2", OverlayMode::Detailed),
        ("detailed", OverlayMode::Detailed),
        ("3", OverlayMode::Full),
        ("FULL", OverlayMode::Full),
    ] {
        assert_eq!(OverlayMode::parse(text), Some(mode), "parse({text:?})");
    }
    assert_eq!(OverlayMode::parse("nope"), None);
    assert_eq!(OverlayMode::parse(""), None);
    assert_eq!(OverlayMode::parse("4"), None);
    assert_eq!(OverlayMode::default(), OverlayMode::Off);
    assert!(!OverlayMode::Off.is_on());
    assert!(OverlayMode::Compact.is_on() && OverlayMode::Detailed.is_on());
    assert!(OverlayMode::Full.is_on());
    for (mode, name) in [
        (OverlayMode::Off, "off"),
        (OverlayMode::Compact, "compact"),
        (OverlayMode::Detailed, "detailed"),
        (OverlayMode::Full, "full"),
    ] {
        assert_eq!(mode.as_str(), name);
        assert_eq!(OverlayMode::parse(mode.as_str()), Some(mode));
    }
}

#[test]
fn toggle_cycles_off_compact_detailed_full() {
    let mut overlay = StatsOverlay::new();
    assert_eq!(overlay.mode(), OverlayMode::Off);
    assert!(!overlay.is_on());
    assert_eq!(overlay.toggle(), OverlayMode::Compact);
    assert_eq!(overlay.toggle(), OverlayMode::Detailed);
    assert_eq!(overlay.toggle(), OverlayMode::Full);
    assert_eq!(overlay.toggle(), OverlayMode::Off);
    assert_eq!(overlay.toggle(), OverlayMode::Compact);
    overlay.set_mode(OverlayMode::Full);
    assert_eq!(overlay.mode(), OverlayMode::Full);
    overlay.set_mode(OverlayMode::Off);
    assert!(overlay.lines().is_empty(), "off has no text");
}

// ---- ring / percentiles --------------------------------------------------

#[test]
fn window_stats_exact_on_known_samples() {
    // 100 samples 1..=100 ms: avg 50.5, p95 = 95, p99 = 99, max = 100.
    let samples: Vec<f32> = (1..=100).map(|i| i as f32).collect();
    let stats = window_stats(&samples);
    assert_eq!(stats.samples, 100);
    assert!((stats.avg_ms - 50.5).abs() < 1e-3, "{stats:?}");
    assert_eq!(stats.p95_ms, 95.0);
    assert_eq!(stats.p99_ms, 99.0);
    assert_eq!(stats.max_ms, 100.0);

    // Unsorted input is sorted first; 10 samples 2,4,..,20: p95 -> 20.
    let unsorted = [10.0, 2.0, 20.0, 4.0, 18.0, 6.0, 16.0, 8.0, 14.0, 12.0];
    let stats = window_stats(&unsorted);
    assert_eq!(stats.avg_ms, 11.0);
    assert_eq!(stats.p95_ms, 20.0);
    assert_eq!(stats.p99_ms, 20.0);
    assert_eq!(stats.max_ms, 20.0);

    // Single sample.
    let stats = window_stats(&[7.5]);
    assert_eq!(stats.samples, 1);
    assert_eq!(
        (stats.avg_ms, stats.p95_ms, stats.p99_ms, stats.max_ms),
        (7.5, 7.5, 7.5, 7.5)
    );

    // Empty / invalid input → all zeros, never NaN.
    for empty in [&[][..], &[f32::NAN, f32::INFINITY, -1.0][..]] {
        let stats = window_stats(empty);
        assert_eq!(stats, WindowStats::default());
        assert!(stats.avg_ms.is_finite() && stats.max_ms.is_finite());
    }
}

#[test]
fn ring_buffer_keeps_newest_samples_and_reports_percentiles() {
    let mut overlay = StatsOverlay::new();
    let total = STATS_RING_LEN + 50;
    for i in 0..total {
        // The first 190 samples are 3 ms, the last 100 are 10 ms.
        let ms = if i + 100 >= total { 10.0 } else { 3.0 };
        overlay.sample(&sample_at(i as u64, ms), i as f64 * 0.016);
    }
    assert_eq!(overlay.frame_ring().count(), STATS_RING_LEN);
    assert_eq!(overlay.samples(), total as u64);

    // The ring holds the newest 240 samples: 140 of 3 ms then 100 of 10 ms.
    let ring: Vec<f32> = overlay.frame_ring().collect();
    assert_eq!(ring.len(), STATS_RING_LEN);
    assert_eq!(ring[0], 3.0, "oldest kept sample");
    assert_eq!(ring[139], 3.0);
    assert_eq!(ring[140], 10.0);
    assert_eq!(ring[STATS_RING_LEN - 1], 10.0, "newest sample in the tail");

    let stats = overlay.frame_window_stats();
    assert_eq!(stats.samples, STATS_RING_LEN);
    assert_eq!(stats.max_ms, 10.0);
    assert_eq!(
        stats.p95_ms, 10.0,
        "100/240 slow frames exceed the 95th pct"
    );
    assert_eq!(
        stats.p99_ms, 10.0,
        "100/240 slow frames exceed the 99th pct"
    );
    let expected_avg = (140.0 * 3.0 + 100.0 * 10.0) / 240.0;
    assert!((stats.avg_ms - expected_avg).abs() < 0.01, "{stats:?}");
}

#[test]
fn gpu_ring_is_tracked_separately() {
    let mut overlay = StatsOverlay::new();
    for i in 0..10 {
        let mut sample = rich_sample();
        sample.gpu_ms = 1.0 + i as f32;
        overlay.sample(&sample, i as f64 / 60.0);
    }
    let stats = overlay.gpu_window_stats();
    assert_eq!(stats.samples, 10);
    assert_eq!(stats.max_ms, 10.0);
    assert!((stats.avg_ms - 5.5).abs() < 0.01);
    assert_eq!(overlay.gpu_ms().map(|v| v > 0.0), Some(true));
}

// ---- EMA smoothing -------------------------------------------------------

#[test]
fn fps_ema_is_stable_and_converges() {
    // Constant 8.333 ms (120 FPS) — the EMA starts at the first sample value
    // and stays there.
    let mut overlay = StatsOverlay::new();
    let frame = 1000.0 / 120.0;
    for i in 0..600 {
        overlay.sample(&sample_at(i, frame), i as f64 / 120.0);
    }
    assert!(
        (overlay.fps() - 120.0).abs() < 0.05,
        "fps {}",
        overlay.fps()
    );
    assert!((overlay.frame_ms() - frame).abs() < 0.01);

    // Alternating 60 / 120 FPS converges to the mean of the instantaneous FPS
    // values (80) and stays inside the 60..120 band.
    let mut overlay = StatsOverlay::new();
    let mut t: f64 = 0.0;
    for i in 0..4000 {
        let ms = if i % 2 == 0 {
            1000.0 / 60.0
        } else {
            1000.0 / 120.0
        };
        t += (ms / 1000.0) as f64;
        overlay.sample(&sample_at(i, ms), t);
    }
    let fps = overlay.fps();
    assert!(fps > 76.0 && fps < 84.0, "ema fps {fps}");
    let frame = overlay.frame_ms();
    assert!((8.3..=16.7).contains(&frame), "ema frame {frame}");

    // A sudden drop to 20 FPS moves the EMA down but not below the input.
    let mut overlay = StatsOverlay::new();
    let mut t = 0.0;
    for _ in 0..120 {
        t += 1.0 / 60.0;
        overlay.sample(&sample_at(0, 1000.0 / 60.0), t);
    }
    let before = overlay.fps();
    for _ in 0..30 {
        t += 0.05;
        overlay.sample(&sample_at(0, 50.0), t);
    }
    let after = overlay.fps();
    assert!(
        after < before && after >= 20.0,
        "before {before} after {after}"
    );
}

#[test]
fn ema_survives_zero_dt_burst_and_clock_jumps() {
    let mut overlay = StatsOverlay::new();
    for _ in 0..200 {
        overlay.sample(&sample_at(0, 50.0), 1.0); // identical timestamp
    }
    assert!(
        overlay.fps() > 19.9 && overlay.fps() < 20.1,
        "{}",
        overlay.fps()
    );
    // A backwards clock must not produce NaN / negative values.
    overlay.sample(&sample_at(0, 5.0), 0.25);
    assert!(overlay.fps().is_finite() && overlay.fps() > 0.0);
    overlay.sample(&sample_at(0, f32::NAN), 0.5);
    assert!(overlay.fps().is_finite() && overlay.frame_ms().is_finite());
    overlay.sample(&sample_at(0, f32::INFINITY), 0.75);
    assert!(overlay.fps().is_finite() && overlay.frame_ms().is_finite());
}

// ---- hitches -------------------------------------------------------------

#[test]
fn hitch_counters_use_strict_thresholds() {
    let mut overlay = StatsOverlay::new();
    let frames = [
        16.7, // exactly 16.7 ms is not a hitch (strict >)
        16.71, 20.0, 33.0, // exactly 33 ms is not a 33 ms hitch
        33.1, 40.0, 16.0,
    ];
    for (i, ms) in frames.iter().enumerate() {
        overlay.sample(&sample_at(i as u64, *ms), i as f64 / 60.0);
    }
    assert_eq!(
        overlay.hitches(),
        (5, 2),
        "16.7: 16.71/20/33/33.1/40, 33: 33.1/40"
    );
}

// ---- formatting ----------------------------------------------------------

#[test]
fn compact_line_is_a_single_summary_line() {
    let mut overlay = StatsOverlay::with_mode(OverlayMode::Compact);
    overlay.sample(&rich_sample(), 100.0);
    assert_eq!(overlay.lines().len(), 1);
    let line = &overlay.lines()[0];
    assert_eq!(
        line, "FPS 417 | frame 2.4 ms (p99 2.4, max 2.4) | GPU 1.17 ms (49%) | draws 4254",
        "{line}"
    );
    assert_eq!(overlay.line_kind(0), StatsLineKind::Header);
}

#[test]
fn compact_zero_gpu_prints_na() {
    let mut sample = rich_sample();
    sample.gpu_ms = 0.0;
    let mut overlay = StatsOverlay::with_mode(OverlayMode::Compact);
    overlay.sample(&sample, 1.0);
    let line = &overlay.lines()[0];
    assert!(line.contains("| GPU n/a |"), "{line}");
    assert!(!line.contains("GPU 0"), "{line}");
    assert_eq!(overlay.gpu_ms(), None);
}

#[test]
fn detailed_contains_all_readouts() {
    let overlay = detailed_overlay();
    let lines = overlay.lines();
    let text = joined(&overlay);
    assert_eq!(lines.len(), 7, "{text}");
    // 1. Header: summary + frame number.
    assert!(
        lines[0].starts_with(
            "FPS 417 | frame 2.4 ms (p99 2.4, max 2.4) | GPU 1.17 ms (49%) | draws 4254 | frame #123456"
        ),
        "{}",
        lines[0]
    );
    // 2. CPU breakdown, other = cpu - enc - sub.
    assert_eq!(lines[1], "CPU 1.55 ms (enc 0.44, sub 0.31, other 0.80)");
    // 3. Process stats.
    assert_eq!(
        lines[2],
        "proc RAM 559 MB (priv 1371, peak 1900) | proc CPU 37% / 24 thr"
    );
    // 4. GPU memory.
    assert_eq!(
        lines[3],
        "VRAM 612 / 12288 MB (tex 362, geom 235, blocks 1234)"
    );
    // 5. Simulation.
    assert_eq!(
        lines[4],
        "sim tick 1.28 ms, 60 Hz, sim/real 1.00, agents 1000, npcs 30"
    );
    // 6. Scene.
    assert_eq!(
        lines[5],
        "vis 7905/12050, batches 988, draws 4254 (ui 120), tris 4.1M, details 6200, views 1"
    );
    // 7. Hitches.
    assert_eq!(lines[6], "hitches 16.7ms: 0 | 33ms: 0");
    assert_eq!(overlay.line_kind(0), StatsLineKind::Header);
    assert_eq!(overlay.line_kind(1), StatsLineKind::Info);
    assert_eq!(overlay.line_kind(6), StatsLineKind::Info);
    // Detailed must not contain the Full-only rows.
    assert!(!text.contains("gpu passes"), "{text}");
    assert!(!text.contains("frame ms "), "{text}");
}

#[test]
fn detailed_omits_missing_values() {
    // Default sample (everything zero): only the header and the hitch row
    // survive; no CPU / proc / VRAM / sim / scene rows.
    let mut overlay = StatsOverlay::with_mode(OverlayMode::Detailed);
    overlay.sample(&FrameSample::default(), 1.0);
    let text = joined(&overlay);
    assert!(text.contains("GPU n/a"), "{text}");
    assert!(text.contains("hitches 16.7ms: 0 | 33ms: 0"), "{text}");
    for absent in [
        "VRAM", "proc RAM", "proc CPU", "sim tick", "vis ", "tris", "CPU ",
    ] {
        assert!(!text.contains(absent), "unexpected {absent:?} in {text:?}");
    }
    assert_eq!(overlay.lines().len(), 2, "{text}");

    // GPU alloc without a known budget / blocks / textures shrinks the row.
    let mut sample = rich_sample();
    sample.gpu_budget_mb = 0.0;
    sample.gpu_alloc_blocks = 0;
    sample.textures_mb = 0.0;
    let mut overlay = StatsOverlay::with_mode(OverlayMode::Detailed);
    overlay.sample(&sample, 1.0);
    assert!(
        joined(&overlay).contains("VRAM 612 MB (geom 235)"),
        "{}",
        joined(&overlay)
    );

    // A GPU alloc of zero hides the whole VRAM row.
    let mut sample = rich_sample();
    sample.gpu_alloc_mb = 0.0;
    let mut overlay = StatsOverlay::with_mode(OverlayMode::Detailed);
    overlay.sample(&sample, 1.0);
    assert!(!joined(&overlay).contains("VRAM"), "{}", joined(&overlay));
}

#[test]
fn formatting_handles_nan_inf_and_huge_values() {
    let mut sample = rich_sample();
    sample.frame_ms = f32::NAN;
    sample.cpu_ms = f32::INFINITY;
    sample.gpu_ms = f32::NAN;
    sample.process_rss_mb = f32::NEG_INFINITY;
    sample.gpu_alloc_mb = f32::NAN;
    sample.sim_ratio = f32::INFINITY;
    sample.triangles = u64::MAX;
    sample.draw_calls = u32::MAX;
    sample.frame_index = u64::MAX;
    let mut overlay = StatsOverlay::with_mode(OverlayMode::Full);
    overlay.sample(&sample, 5.0);
    let text = joined(&overlay);
    for bad in ["NaN", "inf", "Inf", "NAN"] {
        assert!(!text.contains(bad), "found {bad} in {text}");
    }
    // Huge triangle counts still use the compact suffix form.
    assert!(text.contains("tris 18446744073709.6M"), "{text}");
    assert!(text.contains(&format!("draws {}", u32::MAX)), "{text}");

    // Huge but finite frame time.
    let sample = FrameSample {
        frame_ms: 1e9,
        ..FrameSample::default()
    };
    let mut overlay = StatsOverlay::with_mode(OverlayMode::Compact);
    overlay.sample(&sample, 1.0);
    let line = &overlay.lines()[0];
    assert!(line.contains("FPS 0 |"), "{line}");
    assert!(line.contains("frame 1000000000.0 ms"), "{line}");
}

#[test]
fn text_refreshes_at_most_four_times_per_second() {
    let mut overlay = StatsOverlay::with_mode(OverlayMode::Compact);
    overlay.sample(&sample_at(1, 10.0), 0.0);
    let first = overlay.lines()[0].clone();
    // 10 ms later: the ring / percentiles changed, the text did not.
    overlay.sample(&sample_at(2, 90.0), 0.010);
    assert_eq!(overlay.lines()[0], first, "not refreshed before 250 ms");
    assert_eq!(overlay.frame_window_stats().max_ms, 90.0, "ring is live");
    // Still throttled just below the interval.
    overlay.sample(&sample_at(3, 90.0), STATS_TEXT_REFRESH_SECS - 0.001);
    assert_eq!(overlay.lines()[0], first);
    // After the refresh interval the text catches up.
    overlay.sample(&sample_at(4, 90.0), STATS_TEXT_REFRESH_SECS + 0.001);
    assert_ne!(overlay.lines()[0], first);
    assert!(
        overlay.lines()[0].contains("max 90.0"),
        "{}",
        overlay.lines()[0]
    );
}

#[test]
fn off_mode_formats_nothing_and_keeps_state() {
    let mut overlay = StatsOverlay::new();
    overlay.sample(&rich_sample(), 1.0);
    overlay.sample(&rich_sample(), 2.0);
    assert!(overlay.lines().is_empty(), "off keeps no text");
    assert_eq!(overlay.samples(), 2);
    // Everything was still tracked while hidden.
    overlay.set_mode(OverlayMode::Compact);
    assert_eq!(overlay.lines().len(), 1);
    assert!(
        overlay.lines()[0].contains("draws 4254"),
        "{}",
        overlay.lines()[0]
    );
    // Switching back off drops the text again.
    overlay.set_mode(OverlayMode::Off);
    assert!(overlay.lines().is_empty());
    overlay.sample(&rich_sample(), 3.0);
    assert!(overlay.lines().is_empty());
    assert_eq!(overlay.samples(), 3);
}

// ---- full mode -----------------------------------------------------------

#[test]
fn full_adds_pass_table_and_sparkline() {
    let mut overlay = StatsOverlay::with_mode(OverlayMode::Full);
    for i in 0..30 {
        let mut sample = rich_sample();
        sample.frame_ms = 10.0 + (i % 3) as f32;
        overlay.sample(&sample, 100.0 + i as f64 / 60.0);
    }
    let lines = overlay.lines();
    assert_eq!(lines.len(), 7 + 1 + 9 + 1, "{}", joined(&overlay));
    // Pass table sorted descending by ms, only positive passes listed.
    assert_eq!(lines[7], "gpu passes (9)");
    assert_eq!(lines[8], "  Shadow 0.32 ms");
    assert_eq!(lines[9], "  GBuffer 0.22 ms");
    assert_eq!(lines[10], "  UI 0.05 ms");
    assert_eq!(lines[11], "  Lighting 0.02 ms");
    assert_eq!(lines[16], "  Present 0.01 ms");
    assert_eq!(overlay.line_kind(7), StatsLineKind::Info);
    assert_eq!(overlay.line_kind(8), StatsLineKind::Muted);
    // Sparkline row: block characters scaled to the window maximum.
    let spark = lines[17].clone();
    assert!(spark.starts_with("frame ms "), "{spark}");
    assert!(
        spark.contains('█'),
        "max sample gets the tallest bar: {spark}"
    );
    assert!(spark.contains('▇'), "{spark}");
    assert!(spark.ends_with("max 12.0"), "{spark}");
    assert_eq!(overlay.line_kind(17), StatsLineKind::Accent);
}

#[test]
fn sparkline_is_bounded_and_empty_without_data() {
    let overlay = StatsOverlay::new();
    assert_eq!(overlay.sparkline(), "");
    let mut overlay = StatsOverlay::new();
    overlay.sample(&sample_at(0, 0.0), 0.0);
    assert_eq!(overlay.sparkline(), "", "all-zero window has no bars");

    let mut overlay = StatsOverlay::new();
    for i in 0..(STATS_RING_LEN + 20) {
        let ms = if i % 2 == 0 { 5.0 } else { 10.0 };
        overlay.sample(&sample_at(i as u64, ms), i as f64 * 0.01);
    }
    let spark = overlay.sparkline();
    assert_eq!(spark.chars().count(), STATS_SPARK_LEN);
    assert!(spark.chars().all(|c| SPARK_BLOCKS.contains(&c)), "{spark}");
    assert!(spark.contains('█'), "{spark}");
    assert!(spark.chars().all(|c| c == '█' || c == '▅'), "{spark}");
}

#[test]
fn full_without_gpu_passes_reports_na() {
    let mut sample = rich_sample();
    sample.passes = [("", 0.0); MAX_GPU_PASSES];
    sample.pass_count = 0;
    let mut overlay = StatsOverlay::with_mode(OverlayMode::Full);
    overlay.sample(&sample, 1.0);
    let text = joined(&overlay);
    assert!(text.contains("gpu passes n/a"), "{text}");
}

#[test]
fn push_pass_is_bounded_by_max_passes() {
    let mut sample = FrameSample::default();
    for i in 0..(MAX_GPU_PASSES + 5) {
        sample.push_pass("Shadow", 1.0 + i as f32);
    }
    assert_eq!(sample.pass_count as usize, MAX_GPU_PASSES);
    assert_eq!(sample.passes_iter().count(), MAX_GPU_PASSES);
    // Zero-duration / unnamed / invalid passes are skipped.
    let mut sample = FrameSample::default();
    sample.push_pass("", 1.0);
    sample.push_pass("Zero", 0.0);
    sample.push_pass("NaN", f32::NAN);
    sample.push_pass("Ok", 0.5);
    let passes: Vec<_> = sample.passes_iter().collect();
    assert_eq!(passes, vec![("Ok", 0.5)]);
}

// ---- colour --------------------------------------------------------------

#[test]
fn fps_color_thresholds() {
    assert_eq!(fps_color(60.0), FPS_GOOD);
    assert_eq!(fps_color(55.0), FPS_GOOD);
    assert_eq!(fps_color(30.0), FPS_WARN);
    assert_eq!(fps_color(28.0), FPS_WARN);
    assert_eq!(fps_color(10.0), FPS_BAD);
    assert_eq!(fps_color(f32::NAN), TEXT_MUTED);
    let mut overlay = StatsOverlay::new();
    overlay.sample(&sample_at(0, 1000.0 / 120.0), 0.0);
    assert_eq!(fps_color(overlay.fps()), FPS_GOOD);
}

// ---- tree / layout -------------------------------------------------------

fn overlay_for(mode: OverlayMode, samples: usize) -> StatsOverlay {
    let mut overlay = StatsOverlay::with_mode(mode);
    for i in 0..samples {
        overlay.sample(&rich_sample(), 100.0 + i as f64 / 60.0);
    }
    overlay
}

#[test]
fn off_builds_no_nodes_at_all() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let before = tree.len();
    let overlay = StatsOverlay::new();
    assert!(build_stats_overlay(&mut tree, root, (1920, 1080), &overlay).is_none());
    assert_eq!(tree.len(), before, "off overlay adds zero nodes");
    // Even a filled overlay that was switched off stays empty.
    let mut overlay = overlay_for(OverlayMode::Full, 5);
    overlay.set_mode(OverlayMode::Off);
    assert!(build_stats_overlay(&mut tree, root, (1920, 1080), &overlay).is_none());
    assert_eq!(tree.len(), before);
}

#[test]
fn on_modes_build_panel_and_line_nodes() {
    for (mode, expected_lines) in [
        (OverlayMode::Compact, 1),
        (OverlayMode::Detailed, 7),
        (OverlayMode::Full, 18),
    ] {
        let mut tree = UiTree::new(test_theme());
        let root = tree.root();
        let overlay = overlay_for(mode, 30);
        assert_eq!(overlay.lines().len(), expected_lines, "{mode:?}");
        let nodes = build_stats_overlay(&mut tree, root, (1920, 1080), &overlay)
            .unwrap_or_else(|| panic!("{mode:?} must build nodes"));
        assert_eq!(nodes.lines.len(), expected_lines, "{mode:?}");
        // Panel + one text node per line, nothing else.
        assert_eq!(tree.len(), 1 + 1 + expected_lines, "{mode:?}");
        for id in &nodes.lines {
            assert_eq!(
                tree.node(*id).text(),
                Some(overlay.lines()[id.index() - 2].as_str())
            );
        }
        assert!(tree.node(nodes.panel).children.len() == expected_lines);
    }
}

fn assert_inside_viewport(mode: OverlayMode, viewport: (u32, u32)) {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let overlay = overlay_for(mode, 30);
    let nodes = build_stats_overlay(&mut tree, root, viewport, &overlay)
        .unwrap_or_else(|| panic!("{mode:?} at {viewport:?} must build nodes"));

    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let vp = [viewport.0 as f32, viewport.1 as f32];
    let layout = engine.layout(&tree, &mut shaper, vp, 1.0).clone();

    let panel = layout.rect(nodes.panel);
    assert!(
        panel.w > 0.0 && panel.h > 0.0 && panel.x >= 0.0 && panel.y >= 0.0,
        "{mode:?} {viewport:?}: panel {panel:?}"
    );
    assert!(
        panel.right() <= vp[0] + 0.01 && panel.bottom() <= vp[1] + 0.01,
        "{mode:?} {viewport:?}: panel {panel:?} leaves the viewport"
    );
    // Top-left anchored with the configured margin (dp * scale).
    let scale = UiScale::from_viewport(vp, 1.0).scale;
    let margin = gwe_ui::stats_overlay::STATS_OVERLAY_MARGIN * scale;
    assert!((panel.x - margin).abs() < 0.01, "{mode:?}: {panel:?}");
    assert!((panel.y - margin).abs() < 0.01, "{mode:?}: {panel:?}");

    let mut prev_bottom = panel.y;
    for (index, id) in nodes.lines.iter().enumerate() {
        let r = layout.rect(*id);
        assert!(
            r.w > 0.0 && r.h > 0.0,
            "{mode:?} {viewport:?} line {index} has no size: {r:?}"
        );
        assert!(
            r.x >= panel.x - 0.01 && r.right() <= panel.right() + 0.01,
            "{mode:?} line {index} {r:?} escapes the panel {panel:?}"
        );
        assert!(
            r.y >= prev_bottom - 0.01,
            "{mode:?} line {index} overlaps the previous row: {r:?} after {prev_bottom}"
        );
        assert!(
            r.bottom() <= panel.bottom() + 0.01,
            "{mode:?} line {index} {r:?} below the panel {panel:?}"
        );
        assert!(
            r.y >= 0.0 && r.bottom() <= vp[1] + 0.01,
            "{mode:?} line {index} {r:?} outside the viewport"
        );
        prev_bottom = r.bottom();
    }
}

#[test]
fn layout_stays_inside_720p_viewport() {
    for mode in [
        OverlayMode::Compact,
        OverlayMode::Detailed,
        OverlayMode::Full,
    ] {
        assert_inside_viewport(mode, (1280, 720));
    }
}

#[test]
fn layout_stays_inside_1080p_viewport() {
    for mode in [
        OverlayMode::Compact,
        OverlayMode::Detailed,
        OverlayMode::Full,
    ] {
        assert_inside_viewport(mode, (1920, 1080));
    }
}

#[test]
fn long_lines_are_clamped_to_the_viewport_width() {
    // A tiny viewport forces the ellipsis path: the panel must not grow past
    // the viewport even though the compact line is long.
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let overlay = overlay_for(OverlayMode::Compact, 5);
    let viewport = (320u32, 240u32);
    let nodes = build_stats_overlay(&mut tree, root, viewport, &overlay).unwrap();
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = engine
        .layout(&tree, &mut shaper, [320.0, 240.0], 1.0)
        .clone();
    let panel = layout.rect(nodes.panel);
    assert!(panel.w > 0.0 && panel.h > 0.0, "{panel:?}");
    assert!(panel.right() <= 320.0 + 0.01, "{panel:?}");
    assert!(panel.bottom() <= 240.0 + 0.01, "{panel:?}");
    let line = layout.rect(nodes.lines[0]);
    assert!(
        line.w > 0.0 && line.right() <= panel.right() + 0.01,
        "{line:?}"
    );
}

#[test]
fn built_overlay_draws_vertices_without_touching_input() {
    let mut tree = UiTree::new(test_theme());
    let root = tree.root();
    let overlay = overlay_for(OverlayMode::Detailed, 30);
    let nodes = build_stats_overlay(&mut tree, root, (1280, 720), &overlay).unwrap();
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let layout = engine
        .layout(&tree, &mut shaper, [1280.0, 720.0], 1.0)
        .clone();

    // Display only: no node of the overlay is focusable or catches the pointer.
    for id in std::iter::once(nodes.panel).chain(nodes.lines.iter().copied()) {
        let node = tree.node(id);
        assert!(!node.focusable, "overlay node {id:?} is focusable");
        assert!(!node.pointer_events, "overlay node {id:?} takes pointer");
    }
    // The pointer over the panel hits nothing.
    let panel = layout.rect(nodes.panel);
    assert_eq!(tree.hit_test(&layout, panel.center()), None);

    let mut list = UiDrawList::default();
    list.build_into(&tree, &layout, &mut shaper);
    assert!(!list.vertices.is_empty(), "overlay emits vertices");
    assert!(!list.indices.is_empty(), "overlay emits indices");
}

// ---- plan 63 M1: GPU allocator fields --------------------------------

#[test]
fn vram_line_reports_blocks_allocations_reserved_and_unavailable_budget() {
    let mut sample = rich_sample();
    sample.gpu_alloc_blocks = 200;
    sample.gpu_allocations = 200;
    sample.gpu_block_count = 3;
    sample.gpu_reserved_mb = 800.0;
    sample.gpu_report_available = true;
    sample.gpu_budget_known = false;
    sample.gpu_budget_mb = 0.0;
    sample.gpu_report_age_secs = 0.4;
    let mut overlay = StatsOverlay::with_mode(OverlayMode::Detailed);
    overlay.sample(&sample, 1.0);
    let text = joined(&overlay);
    assert!(
        text.contains(
            "VRAM 612 MB (tex 362, geom 235, blocks 3, allocs 200, reserved 800, budget n/a, age 0.4s)"
        ),
        "{text}"
    );
    // A known budget keeps the `used / budget` form with both counters.
    let mut sample = rich_sample();
    sample.gpu_allocations = 1234;
    sample.gpu_block_count = 3;
    sample.gpu_budget_known = true;
    let mut overlay = StatsOverlay::with_mode(OverlayMode::Detailed);
    overlay.sample(&sample, 1.0);
    let text = joined(&overlay);
    assert!(
        text.contains("VRAM 612 / 12288 MB (tex 362, geom 235, blocks 3, allocs 1234)"),
        "{text}"
    );
}

// ---- plan 63 U1: bounded F3 text cache -------------------------------

#[test]
fn thousand_unique_f3_updates_keep_text_caches_bounded_and_display_correct() {
    let mut overlay = StatsOverlay::with_mode(OverlayMode::Detailed);
    let mut engine = LayoutEngine::new();
    let mut shaper = test_shaper();
    let mut last_header = String::new();
    for i in 0..1000u64 {
        let mut sample = rich_sample();
        sample.frame_index = i;
        // 4 Hz refresh: every sample is a unique `frame #N` header line.
        overlay.sample(&sample, 100.0 + i as f64 * 0.26);
        let mut tree = UiTree::new(test_theme());
        let root = tree.root();
        let nodes = build_stats_overlay(&mut tree, root, (1280, 720), &overlay)
            .unwrap_or_else(|| panic!("iter {i}: overlay must build"));
        let layout = engine
            .layout(&tree, &mut shaper, [1280.0, 720.0], 1.0)
            .clone();
        let mut draw = UiDrawList::default();
        draw.build_into(&tree, &layout, &mut shaper);
        assert!(!draw.text_batches.is_empty(), "iter {i}: no text batches");
        if i == 999 {
            last_header = tree
                .node(nodes.lines[0])
                .text()
                .unwrap_or_default()
                .to_owned();
            assert!(last_header.contains("frame #999"), "{last_header}");
            assert!(draw.glyph_quads > 0, "latest text was drawn");
        }
    }
    let stats = shaper.cache_stats();
    assert_eq!(stats.shaped_capacity, MAX_SHAPED_ENTRIES);
    assert!(stats.shaped_entries <= MAX_SHAPED_ENTRIES, "{stats:?}");
    assert!(stats.shape_cache <= MAX_SHAPED_ENTRIES, "{stats:?}");
    assert!(stats.text_interned <= MAX_INTERNED_TEXTS, "{stats:?}");
    assert!(stats.text_bytes <= MAX_INTERNED_TEXT_BYTES, "{stats:?}");
    assert!(stats.run_interned <= MAX_RUN_SIGNATURES, "{stats:?}");
    assert!(stats.evictions > 0, "old shapes were evicted: {stats:?}");
    assert!(stats.shaped_glyphs > 0, "{stats:?}");
    // The newest header still shapes correctly after older entries were
    // evicted (a cache miss re-shapes instead of returning stale text).
    let id = shaper.shape(&ShapeRequest {
        text: &last_header,
        family: "DroidSans",
        px: 14.0,
        weight: 400,
        wrap: false,
        max_width: None,
        ellipsis: true,
        max_lines: 1,
    });
    assert!(!shaper.shaped(id).glyphs.is_empty());
}
