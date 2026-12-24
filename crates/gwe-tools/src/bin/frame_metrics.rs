//! `frame-metrics` — image statistics and pairwise diff metrics for GWE
//! render screenshots (PNG, 8-bit).
//!
//! Usage:
//!   frame-metrics [--json] [--out <file>] <a.png> [b.png]
//!
//! Single image: size, per-channel (R/G/B/A) and luma min/mean/median/max,
//! luma percentiles p5/p50/p95, a 16-bin luma histogram and the clipping share
//! (luma > 250 and luma < 5).
//!
//! Pair (`a.png b.png`, same size): additionally the mean absolute difference
//! over the RGB channels (and over luma), PSNR and the percentage of pixels
//! whose largest channel difference exceeds 2 / 4 / 8 / 16 LSB.
//!
//! Luma is Rec.709 on the stored 8-bit (sRGB-encoded) values:
//! `Y = 0.2126 R + 0.7152 G + 0.0722 B`. Percentiles use the nearest-rank
//! definition `ceil(p * n) - 1` on the sorted luma samples. The histogram has
//! 16 equal bins of 16 LSB (`bin = min(15, floor(Y * 16 / 256))`).
//!
//! No external binaries are needed: PNG decoding uses the workspace `png`
//! crate already pinned in `Cargo.lock`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufReader, Write as _};
use std::process::ExitCode;

const USAGE: &str = "usage: frame-metrics [--json] [--out <file>] <a.png> [b.png]

  <a.png>        reference image (PNG, 8-bit; RGB/RGBA/grayscale)
  [b.png]        image to compare against <a.png> (must have the same size)
  --json         print the metrics as JSON to stdout
  --out <file>   also write the JSON metrics to <file>
  --quiet        with --out: do not print the text report
  --help         show this help
";

struct Args {
    a: String,
    b: Option<String>,
    json: bool,
    out: Option<String>,
    quiet: bool,
}

fn parse_args() -> Result<Option<Args>, String> {
    let mut positional = Vec::new();
    let mut json = false;
    let mut out = None;
    let mut quiet = false;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(None),
            "--json" => json = true,
            "--quiet" => quiet = true,
            "--out" => out = Some(it.next().ok_or("--out requires a value")?),
            other => {
                if let Some(v) = other.strip_prefix("--out=") {
                    out = Some(v.to_owned());
                } else if other.starts_with('-') {
                    return Err(format!("unknown argument '{other}'"));
                } else {
                    positional.push(other.to_owned());
                }
            }
        }
    }
    match positional.len() {
        0 => Err("missing image path".to_string()),
        1 => Ok(Some(Args {
            a: positional.remove(0),
            b: None,
            json,
            out,
            quiet,
        })),
        2 => {
            let b = positional.pop();
            let a = positional.remove(0);
            Ok(Some(Args {
                a,
                b,
                json,
                out,
                quiet,
            }))
        }
        n => Err(format!("expected 1 or 2 images, got {n}")),
    }
}

/// Decoded 8-bit RGBA image.
struct Image {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

fn load_png(path: &str) -> Result<Image, String> {
    let file = File::open(path).map_err(|e| format!("cannot open {path}: {e}"))?;
    let mut decoder = png::Decoder::new(BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("{path}: png header: {e}"))?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| format!("{path}: png image too large"))?;
    let mut buf = vec![0u8; size];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("{path}: png data: {e}"))?;
    let (width, height) = (info.width, info.height);
    if width == 0 || height == 0 {
        return Err(format!("{path}: empty image {width}x{height}"));
    }
    let bytes = &buf[..info.buffer_size()];
    let pixels = (width as usize) * (height as usize);
    let rgba: Vec<u8> = match info.color_type {
        png::ColorType::Rgba => {
            if bytes.len() < pixels * 4 {
                return Err(format!("{path}: truncated RGBA data"));
            }
            bytes[..pixels * 4].to_vec()
        }
        png::ColorType::Rgb => {
            if bytes.len() < pixels * 3 {
                return Err(format!("{path}: truncated RGB data"));
            }
            let mut out = Vec::with_capacity(pixels * 4);
            for px in bytes[..pixels * 3].chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        png::ColorType::Grayscale => {
            if bytes.len() < pixels {
                return Err(format!("{path}: truncated grayscale data"));
            }
            let mut out = Vec::with_capacity(pixels * 4);
            for &g in &bytes[..pixels] {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            if bytes.len() < pixels * 2 {
                return Err(format!("{path}: truncated grayscale+alpha data"));
            }
            let mut out = Vec::with_capacity(pixels * 4);
            for px in bytes[..pixels * 2].chunks_exact(2) {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            out
        }
        other => return Err(format!("{path}: unsupported PNG colour type {other:?}")),
    };
    Ok(Image {
        width,
        height,
        rgba,
    })
}

/// Per-channel summary in 8-bit LSB units.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ChannelStats {
    min: f64,
    max: f64,
    mean: f64,
    median: f64,
}

/// Single-image metrics.
#[derive(Clone, Debug, PartialEq)]
struct ImageStats {
    width: u32,
    height: u32,
    r: ChannelStats,
    g: ChannelStats,
    b: ChannelStats,
    a: ChannelStats,
    luma: ChannelStats,
    p5: f64,
    p50: f64,
    p95: f64,
    hist16: [u64; 16],
    clip_high_pct: f64,
    clip_low_pct: f64,
}

/// Pairwise difference metrics (`a` vs `b`).
#[derive(Clone, Debug, PartialEq)]
struct DiffStats {
    /// Mean absolute difference over the R/G/B channel samples (LSB).
    mean_abs: f64,
    /// Mean absolute difference of the luma samples (LSB).
    mean_abs_luma: f64,
    /// Largest absolute channel difference of any pixel (LSB).
    max_abs: u32,
    mse: f64,
    /// PSNR in dB over the R/G/B samples; `None` when the images are identical.
    psnr_db: Option<f64>,
    /// Percentage of pixels whose largest R/G/B difference exceeds the threshold.
    gt2_pct: f64,
    gt4_pct: f64,
    gt8_pct: f64,
    gt16_pct: f64,
    differing_pixels_pct: f64,
}

/// Rec.709 luma of an 8-bit sRGB pixel.
fn luma(r: u8, g: u8, b: u8) -> f64 {
    0.2126 * r as f64 + 0.7152 * g as f64 + 0.0722 * b as f64
}

fn channel_stats(values: &[f64]) -> ChannelStats {
    if values.is_empty() {
        return ChannelStats {
            min: 0.0,
            max: 0.0,
            mean: 0.0,
            median: 0.0,
        };
    }
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    let mut sum = 0.0f64;
    for &v in values {
        if v < min {
            min = v;
        }
        if v > max {
            max = v;
        }
        sum += v;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal));
    let median = sorted[(sorted.len() - 1) / 2];
    ChannelStats {
        min,
        max,
        mean: sum / sorted.len() as f64,
        median,
    }
}

/// Nearest-rank percentile (`ceil(p * n) - 1`) on a sorted sample list.
fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let n = sorted.len();
    let rank = (p * n as f64).ceil();
    let idx = if rank <= 1.0 { 0 } else { (rank as usize - 1).min(n - 1) };
    sorted[idx]
}

fn image_stats(img: &Image) -> ImageStats {
    let n = (img.width as usize) * (img.height as usize);
    let mut channels: [Vec<f64>; 4] = [
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
        Vec::with_capacity(n),
    ];
    let mut lumas: Vec<f64> = Vec::with_capacity(n);
    let mut hist16 = [0u64; 16];
    let mut clip_high = 0u64;
    let mut clip_low = 0u64;
    for i in 0..n {
        let p = &img.rgba[i * 4..i * 4 + 4];
        for c in 0..4 {
            channels[c].push(p[c] as f64);
        }
        let y = luma(p[0], p[1], p[2]);
        lumas.push(y);
        let bin = ((y * 16.0 / 256.0).floor() as usize).min(15);
        hist16[bin] += 1;
        if y > 250.0 {
            clip_high += 1;
        }
        if y < 5.0 {
            clip_low += 1;
        }
    }
    let mut sorted_lumas = lumas.clone();
    sorted_lumas.sort_by(|x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal));
    ImageStats {
        width: img.width,
        height: img.height,
        r: channel_stats(&channels[0]),
        g: channel_stats(&channels[1]),
        b: channel_stats(&channels[2]),
        a: channel_stats(&channels[3]),
        luma: channel_stats(&lumas),
        p5: percentile(&sorted_lumas, 0.05),
        p50: percentile(&sorted_lumas, 0.50),
        p95: percentile(&sorted_lumas, 0.95),
        hist16,
        clip_high_pct: 100.0 * clip_high as f64 / n.max(1) as f64,
        clip_low_pct: 100.0 * clip_low as f64 / n.max(1) as f64,
    }
}

fn diff_stats(a: &Image, b: &Image) -> Result<DiffStats, String> {
    if a.width != b.width || a.height != b.height {
        return Err(format!(
            "image size mismatch: {}x{} vs {}x{}",
            a.width, a.height, b.width, b.height
        ));
    }
    let n = (a.width as usize) * (a.height as usize);
    let mut sum_abs = 0.0f64;
    let mut sum_abs_luma = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut max_abs = 0u32;
    let mut differing = 0u64;
    let mut gt2 = 0u64;
    let mut gt4 = 0u64;
    let mut gt8 = 0u64;
    let mut gt16 = 0u64;
    for i in 0..n {
        let pa = &a.rgba[i * 4..i * 4 + 4];
        let pb = &b.rgba[i * 4..i * 4 + 4];
        let mut px_max = 0u32;
        for c in 0..3 {
            let d = (pa[c] as i32 - pb[c] as i32).abs() as u32;
            sum_abs += d as f64;
            sum_sq += (d as f64) * (d as f64);
            px_max = px_max.max(d);
        }
        max_abs = max_abs.max(px_max);
        if px_max > 0 {
            differing += 1;
        }
        if px_max > 2 {
            gt2 += 1;
        }
        if px_max > 4 {
            gt4 += 1;
        }
        if px_max > 8 {
            gt8 += 1;
        }
        if px_max > 16 {
            gt16 += 1;
        }
        let la = luma(pa[0], pa[1], pa[2]);
        let lb = luma(pb[0], pb[1], pb[2]);
        sum_abs_luma += (la - lb).abs();
    }
    let samples = (n * 3).max(1) as f64;
    let mse = sum_sq / samples;
    let psnr_db = if mse <= 0.0 {
        None
    } else {
        Some(10.0 * (255.0f64 * 255.0 / mse).log10())
    };
    let pct = |k: u64| 100.0 * k as f64 / n.max(1) as f64;
    Ok(DiffStats {
        mean_abs: sum_abs / samples,
        mean_abs_luma: sum_abs_luma / n.max(1) as f64,
        max_abs,
        mse,
        psnr_db,
        gt2_pct: pct(gt2),
        gt4_pct: pct(gt4),
        gt8_pct: pct(gt8),
        gt16_pct: pct(gt16),
        differing_pixels_pct: pct(differing),
    })
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn channel_json(c: &ChannelStats) -> String {
    format!(
        "{{\"min\":{:.3},\"max\":{:.3},\"mean\":{:.3},\"median\":{:.3}}}",
        c.min, c.max, c.mean, c.median
    )
}

fn stats_json(path: &str, s: &ImageStats) -> String {
    let hist: Vec<String> = s.hist16.iter().map(|v| v.to_string()).collect();
    format!(
        "{{\"path\":\"{}\",\"width\":{},\"height\":{},\"channels\":{{\"r\":{},\"g\":{},\"b\":{},\"a\":{},\"luma\":{}}},\"luma_percentiles\":{{\"p5\":{:.3},\"p50\":{:.3},\"p95\":{:.3}}},\"histogram16\":[{}],\"clipping\":{{\"high_gt250_pct\":{:.4},\"low_lt5_pct\":{:.4}}}}}",
        json_escape(path),
        s.width,
        s.height,
        channel_json(&s.r),
        channel_json(&s.g),
        channel_json(&s.b),
        channel_json(&s.a),
        channel_json(&s.luma),
        s.p5,
        s.p50,
        s.p95,
        hist.join(","),
        s.clip_high_pct,
        s.clip_low_pct
    )
}

fn diff_json(d: &DiffStats) -> String {
    let psnr = match d.psnr_db {
        Some(v) => format!("{v:.3}"),
        None => "null".to_string(),
    };
    format!(
        "{{\"mean_abs_diff\":{:.4},\"mean_abs_diff_luma\":{:.4},\"max_abs_diff\":{},\"mse\":{:.4},\"psnr_db\":{},\"gt2_pct\":{:.3},\"gt4_pct\":{:.3},\"gt8_pct\":{:.3},\"gt16_pct\":{:.3},\"differing_pixels_pct\":{:.3}}}",
        d.mean_abs,
        d.mean_abs_luma,
        d.max_abs,
        d.mse,
        psnr,
        d.gt2_pct,
        d.gt4_pct,
        d.gt8_pct,
        d.gt16_pct,
        d.differing_pixels_pct
    )
}

fn full_json(a_path: &str, a: &ImageStats, b: Option<(&str, &ImageStats)>, diff: Option<&DiffStats>) -> String {
    let mut out = String::from("{\n  \"a\": ");
    out.push_str(&stats_json(a_path, a));
    if let Some((b_path, b)) = b {
        out.push_str(",\n  \"b\": ");
        out.push_str(&stats_json(b_path, b));
    } else {
        out.push_str(",\n  \"b\": null");
    }
    match diff {
        Some(d) => {
            out.push_str(",\n  \"diff\": ");
            out.push_str(&diff_json(d));
        }
        None => out.push_str(",\n  \"diff\": null"),
    }
    out.push_str("\n}\n");
    out
}

fn channel_text(name: &str, c: &ChannelStats) -> String {
    format!(
        "  {name:<4} min {:>7.2}  max {:>7.2}  mean {:>8.3}  median {:>7.2}",
        c.min, c.max, c.mean, c.median
    )
}

fn text_report(a_path: &str, a: &ImageStats, b: Option<(&str, &ImageStats)>, diff: Option<&DiffStats>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "A: {} ({}x{})", a_path, a.width, a.height);
    let _ = writeln!(out, "{}", channel_text("R", &a.r));
    let _ = writeln!(out, "{}", channel_text("G", &a.g));
    let _ = writeln!(out, "{}", channel_text("B", &a.b));
    let _ = writeln!(out, "{}", channel_text("A", &a.a));
    let _ = writeln!(out, "{}", channel_text("luma", &a.luma));
    let _ = writeln!(
        out,
        "  luma percentiles p5 {:>7.2}  p50 {:>7.2}  p95 {:>7.2}",
        a.p5, a.p50, a.p95
    );
    let hist: Vec<String> = a.hist16.iter().map(|v| v.to_string()).collect();
    let _ = writeln!(out, "  histogram16 [{}]", hist.join(" "));
    let _ = writeln!(
        out,
        "  clipping >250 {:>6.3}%  <5 {:>6.3}%",
        a.clip_high_pct, a.clip_low_pct
    );
    if let (Some((b_path, b)), Some(d)) = (b, diff) {
        let _ = writeln!(out, "B: {} ({}x{})", b_path, b.width, b.height);
        let _ = writeln!(out, "{}", channel_text("R", &b.r));
        let _ = writeln!(out, "{}", channel_text("G", &b.g));
        let _ = writeln!(out, "{}", channel_text("B", &b.b));
        let _ = writeln!(out, "{}", channel_text("luma", &b.luma));
        let _ = writeln!(
            out,
            "  luma percentiles p5 {:>7.2}  p50 {:>7.2}  p95 {:>7.2}",
            b.p5, b.p50, b.p95
        );
        let _ = writeln!(
            out,
            "  clipping >250 {:>6.3}%  <5 {:>6.3}%",
            b.clip_high_pct, b.clip_low_pct
        );
        let _ = writeln!(out, "diff (A vs B):");
        let _ = writeln!(
            out,
            "  mean abs diff {:.4} LSB (RGB samples), luma {:.4} LSB, max {:.0}",
            d.mean_abs, d.mean_abs_luma, d.max_abs
        );
        match d.psnr_db {
            Some(p) => {
                let _ = writeln!(out, "  PSNR {:.3} dB (MSE {:.4})", p, d.mse);
            }
            None => {
                let _ = writeln!(out, "  PSNR inf (identical images)");
            }
        }
        let _ = writeln!(
            out,
            "  pixels >2 {:.3}%  >4 {:.3}%  >8 {:.3}%  >16 {:.3}%  differing {:.3}%",
            d.gt2_pct, d.gt4_pct, d.gt8_pct, d.gt16_pct, d.differing_pixels_pct
        );
    }
    out
}

/// Compact map of the numeric fields (used by tests and `--json` consumers).
#[allow(dead_code)]
fn metrics_map(a: &ImageStats, diff: Option<&DiffStats>) -> BTreeMap<String, f64> {
    let mut m = BTreeMap::new();
    m.insert("luma_mean".to_string(), a.luma.mean);
    m.insert("luma_median".to_string(), a.luma.median);
    m.insert("luma_p5".to_string(), a.p5);
    m.insert("luma_p50".to_string(), a.p50);
    m.insert("luma_p95".to_string(), a.p95);
    m.insert("clip_high_pct".to_string(), a.clip_high_pct);
    m.insert("clip_low_pct".to_string(), a.clip_low_pct);
    if let Some(d) = diff {
        m.insert("mean_abs_diff".to_string(), d.mean_abs);
        m.insert("gt2_pct".to_string(), d.gt2_pct);
        m.insert("gt4_pct".to_string(), d.gt4_pct);
        m.insert("gt8_pct".to_string(), d.gt8_pct);
        m.insert("gt16_pct".to_string(), d.gt16_pct);
        if let Some(p) = d.psnr_db {
            m.insert("psnr_db".to_string(), p);
        }
    }
    m
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(Some(a)) => a,
        Ok(None) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("error: {e}");
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let img_a = match load_png(&args.a) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    let stats_a = image_stats(&img_a);
    let (img_b, stats_b, diff) = match &args.b {
        Some(path) => {
            let img_b = match load_png(path) {
                Ok(i) => i,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::from(1);
                }
            };
            let stats_b = image_stats(&img_b);
            let diff = match diff_stats(&img_a, &img_b) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::from(1);
                }
            };
            (Some(img_b), Some(stats_b), Some(diff))
        }
        None => (None, None, None),
    };
    let b_view = match (&args.b, &stats_b) {
        (Some(path), Some(s)) => Some((path.as_str(), s)),
        _ => None,
    };
    let json = full_json(&args.a, &stats_a, b_view, diff.as_ref());
    if let Some(out) = &args.out {
        let res = (|| -> Result<(), String> {
            if let Some(parent) = std::path::Path::new(out).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
                }
            }
            let mut f = File::create(out).map_err(|e| format!("create {out}: {e}"))?;
            f.write_all(json.as_bytes()).map_err(|e| format!("write {out}: {e}"))
        })();
        if let Err(e) = res {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    }
    if args.json {
        print!("{json}");
    } else if !args.quiet {
        print!("{}", text_report(&args.a, &stats_a, b_view, diff.as_ref()));
    }
    let _ = img_b;
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(w: u32, h: u32, pixels: &[[u8; 4]]) -> Image {
        let mut rgba = Vec::new();
        for p in pixels {
            rgba.extend_from_slice(p);
        }
        Image {
            width: w,
            height: h,
            rgba,
        }
    }

    #[test]
    fn single_image_stats_are_exact() {
        let img = image(
            2,
            2,
            &[
                [0, 0, 0, 255],
                [255, 255, 255, 255],
                [10, 20, 30, 255],
                [100, 200, 50, 255],
            ],
        );
        let s = image_stats(&img);
        assert_eq!((s.width, s.height), (2, 2));
        assert_eq!(s.r.min, 0.0);
        assert_eq!(s.r.max, 255.0);
        assert!((s.r.mean - (0.0 + 255.0 + 10.0 + 100.0) / 4.0).abs() < 1e-9);
        assert!(s.a.min == 255.0 && s.a.max == 255.0);
        // Luma: 0, 255, 0.2126*10+0.7152*20+0.0722*30, 0.2126*100+0.7152*200+0.0722*50
        assert!((s.luma.min - 0.0).abs() < 1e-9);
        assert!((s.luma.max - 255.0).abs() < 1e-9);
        assert!((s.p50 - (s.luma.median)).abs() < 1e-9);
        assert!((s.clip_high_pct - 25.0).abs() < 1e-9);
        assert!((s.clip_low_pct - 25.0).abs() < 1e-9);
        assert_eq!(s.hist16[0], 1);
        assert_eq!(s.hist16[15], 1);
        assert_eq!(s.hist16.iter().sum::<u64>(), 4);
    }

    #[test]
    fn identical_images_have_zero_diff_and_infinite_psnr() {
        let px = [
            [10, 20, 30, 255],
            [40, 50, 60, 255],
            [70, 80, 90, 255],
            [0, 0, 0, 255],
        ];
        let a = image(2, 2, &px);
        let b = image(2, 2, &px);
        let d = diff_stats(&a, &b).expect("diff");
        assert_eq!(d.mean_abs, 0.0);
        assert_eq!(d.max_abs, 0);
        assert_eq!(d.psnr_db, None);
        assert_eq!(d.gt2_pct, 0.0);
        assert_eq!(d.differing_pixels_pct, 0.0);
    }

    #[test]
    fn pair_diff_thresholds_and_psnr() {
        // One pixel differs by 10 on R (0 -> 10), others identical.
        let a = image(
            2,
            2,
            &[
                [0, 0, 0, 255],
                [50, 50, 50, 255],
                [100, 100, 100, 255],
                [200, 200, 200, 255],
            ],
        );
        let b = image(
            2,
            2,
            &[
                [10, 0, 0, 255],
                [54, 50, 50, 255],
                [100, 100, 100, 255],
                [200, 200, 200, 255],
            ],
        );
        let d = diff_stats(&a, &b).expect("diff");
        assert!((d.mean_abs - (10.0 + 4.0) / 12.0).abs() < 1e-9);
        assert_eq!(d.max_abs, 10);
        assert!((d.gt2_pct - 50.0).abs() < 1e-9, "2 of 4 pixels over 2 LSB");
        assert!((d.gt4_pct - 25.0).abs() < 1e-9, "only the 10 LSB pixel is over 4");
        assert!((d.gt8_pct - 25.0).abs() < 1e-9, "only the 10 LSB pixel is over 8");
        assert!((d.gt16_pct - 0.0).abs() < 1e-9);
        let mse = (100.0 + 16.0) / 12.0;
        let expect = 10.0 * (255.0f64 * 255.0 / mse).log10();
        assert!((d.psnr_db.expect("psnr") - expect).abs() < 1e-6);
    }

    #[test]
    fn size_mismatch_is_an_error() {
        let a = image(1, 1, &[[0, 0, 0, 255]]);
        let b = image(2, 1, &[[0, 0, 0, 255], [0, 0, 0, 255]]);
        assert!(diff_stats(&a, &b).is_err());
    }

    #[test]
    fn json_contains_all_fields() {
        let a = image(1, 1, &[[10, 20, 30, 255]]);
        let b = image(1, 1, &[[12, 20, 30, 255]]);
        let sa = image_stats(&a);
        let sb = image_stats(&b);
        let d = diff_stats(&a, &b).expect("diff");
        let json = full_json("a.png", &sa, Some(("b.png", &sb)), Some(&d));
        for key in [
            "\"channels\"",
            "\"luma_percentiles\"",
            "\"histogram16\"",
            "\"clipping\"",
            "\"mean_abs_diff\"",
            "\"psnr_db\"",
            "\"gt2_pct\"",
            "\"gt4_pct\"",
            "\"gt8_pct\"",
            "\"gt16_pct\"",
        ] {
            assert!(json.contains(key), "JSON missing {key}: {json}");
        }
        let single = full_json("a.png", &sa, None, None);
        assert!(single.contains("\"diff\": null"));
        assert!(single.contains("\"b\": null"));
    }
}
