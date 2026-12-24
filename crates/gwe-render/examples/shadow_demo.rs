//! Wave 11 visual stage 2 demo: cascaded shadow maps (CSM) + exposure /
//! tone mapping on the real GPU (headless wgpu device, 3 render views).
//!
//! Renders the built-in test scene (13 cubes over the ground plane) plus a
//! small world mesh (3 boxes, one material batch each) under the default sun
//! from `Environment::default()`:
//!
//! * `w11_shadow_off.png` / `w11_shadow_on.png` (and `_3casc`, `_5x5pcf`),
//! * `w11_tonemap_none.png`, `w11_tonemap_reinhard.png`, `w11_tonemap_aces.png`,
//!   `w11_tonemap_aces_exp15.png`,
//! * pixel checks: shadows darken the shadowed pixels (>= 25 %), never
//!   brighten any pixel, secondary view insets (ScopeLens / RearView composited
//!   into Primary) also contain shadows; tonemap None + exposure 1 is
//!   byte-identical to the baseline, Reinhard/ACES change the statistics,
//! * a metrics table: GPU Shadow/Scene/Composite per view, CPU frame/encode,
//!   shadow passes / draw calls / triangles for 1024 vs 2048 and 2 vs 3
//!   cascades (60 frames per configuration).
//!
//! Usage: `cargo run -p gwe-render --example shadow_demo -- [out_dir]`
//! (`out_dir` defaults to `$PI_SCRATCH_DIR` or the current directory).

use std::sync::Arc;

use gwe_profiler::{ProfileConfig, ProfileMode};
use gwe_render::{
    Renderer, RendererConfig, ShadowSettings, TonemapMode, TonemapSettings, WorldMesh,
    WorldTexture,
};
use gwe_rhi::{Device, DeviceDesc, RhiInstance};
use gwe_rhi_wgpu::WgpuInstance;

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;

fn save_png(path: &str, width: u32, height: u32, data: &[u8]) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| format!("create {path}: {e}"))?;
    let mut encoder = png::Encoder::new(file, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(data).map_err(|e| e.to_string())
}

fn render_frames(renderer: &mut Renderer, device: &dyn Device, frames: u32) {
    for _ in 0..frames {
        renderer.frame(None).expect("frame");
        device.poll(false);
    }
}

/// Renders `warm` frames and reads back the Primary target (RGBA8).
fn capture(renderer: &mut Renderer, device: &dyn Device, warm: u32) -> Vec<u8> {
    render_frames(renderer, device, warm);
    device.poll(true);
    device
        .read_texture(renderer.primary_texture())
        .expect("read primary")
        .data
}

fn lum(p: &[u8]) -> f32 {
    (0.2126 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.0722 * p[2] as f32) / 255.0
}

#[derive(Default, Clone, Copy)]
struct Compare {
    pixels: u64,
    identical: u64,
    darkened: u64,
    brightened: u64,
    /// Mean relative darkening `1 - lum_on/lum_off` over the darkened pixels.
    mean_darkening: f64,
    /// Largest positive luminance delta (on - off) in 0..1 units.
    max_brighten: f32,
    /// Largest darkening delta (off - on) in 0..1 units.
    max_darken: f32,
}

fn compare(off: &[u8], on: &[u8]) -> Compare {
    let mut c = Compare::default();
    let mut dark_sum = 0.0f64;
    let n = (off.len() / 4).min(on.len() / 4);
    for i in 0..n {
        let a = &off[i * 4..i * 4 + 4];
        let b = &on[i * 4..i * 4 + 4];
        c.pixels += 1;
        if a == b {
            c.identical += 1;
            continue;
        }
        let la = lum(a);
        let lb = lum(b);
        let d = la - lb;
        if d > 2.0 / 255.0 {
            c.darkened += 1;
            dark_sum += (d as f64) / (la as f64).max(1e-3);
            c.max_darken = c.max_darken.max(d);
        } else if d < -1.0 / 255.0 {
            c.brightened += 1;
            c.max_brighten = c.max_brighten.max(-d);
        }
    }
    if c.darkened > 0 {
        c.mean_darkening = dark_sum / c.darkened as f64;
    }
    c
}

/// Darkening count inside a pixel rectangle (e.g. a secondary view inset).
fn compare_rect(off: &[u8], on: &[u8], x0: u32, y0: u32, x1: u32, y1: u32) -> Compare {
    let mut c = Compare::default();
    let mut dark_sum = 0.0f64;
    for y in y0..y1.min(HEIGHT) {
        for x in x0..x1.min(WIDTH) {
            let o = ((y * WIDTH + x) * 4) as usize;
            let a = &off[o..o + 4];
            let b = &on[o..o + 4];
            c.pixels += 1;
            if a == b {
                c.identical += 1;
                continue;
            }
            let la = lum(a);
            let lb = lum(b);
            let d = la - lb;
            if d > 2.0 / 255.0 {
                c.darkened += 1;
                dark_sum += (d as f64) / (la as f64).max(1e-3);
                c.max_darken = c.max_darken.max(d);
            } else if d < -1.0 / 255.0 {
                c.brightened += 1;
                c.max_brighten = c.max_brighten.max(-d);
            }
        }
    }
    if c.darkened > 0 {
        c.mean_darkening = dark_sum / c.darkened as f64;
    }
    c
}

struct ImageStats {
    mean_lum: f64,
    std_lum: f64,
    mean_rgb: [f64; 3],
}

fn stats(data: &[u8]) -> ImageStats {
    let n = (data.len() / 4).max(1) as f64;
    let mut sum = 0.0f64;
    let mut sum2 = 0.0f64;
    let mut rgb = [0.0f64; 3];
    for p in data.chunks_exact(4) {
        let l = lum(p) as f64;
        sum += l;
        sum2 += l * l;
        for c in 0..3 {
            rgb[c] += p[c] as f64 / 255.0;
        }
    }
    let mean = sum / n;
    ImageStats {
        mean_lum: mean,
        std_lum: (sum2 / n - mean * mean).max(0.0).sqrt(),
        mean_rgb: [rgb[0] / n, rgb[1] / n, rgb[2] / n],
    }
}

/// Builds a box mesh (pos(3) uv(2) normal(3), 24 vertices, 36 indices) in the
/// world vertex layout.
fn push_box(mesh: &mut WorldMesh, center: [f32; 3], half: [f32; 3]) {
    let faces: [([f32; 3], [f32; 3], [f32; 3]); 6] = [
        ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([0.0, 0.0, -1.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([1.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.0, 1.0, 0.0]),
        ([-1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
        ([0.0, 1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]),
        ([0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
    ];
    let corners: [(f32, f32, f32, f32); 4] = [
        (-1.0, -1.0, 0.0, 1.0),
        (1.0, -1.0, 1.0, 1.0),
        (1.0, 1.0, 1.0, 0.0),
        (-1.0, 1.0, 0.0, 0.0),
    ];
    for (n, u, v) in faces.iter() {
        let base = (mesh.vertices.len() / 10) as u32;
        for (su, sv, tu, tv) in corners.iter() {
            let mut p = [0.0f32; 3];
            for c in 0..3 {
                let local =
                    n[c] * half[c] + u[c] * half[c] * su + v[c] * half[c] * sv;
                p[c] = center[c] + local;
            }
            mesh.vertices.extend_from_slice(&[
                p[0], p[1], p[2], *tu, *tv, n[0], n[1], n[2], 0.0, 0.0,
            ]);
        }
        mesh.indices
            .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
}

/// Small world mesh: three boxes outside the cube ring, one batch each.
fn demo_world() -> (WorldMesh, Vec<WorldTexture>, Vec<gwe_render::MaterialBatch>) {
    let mut mesh = WorldMesh::default();
    let boxes: [([f32; 3], [f32; 3]); 3] = [
        ([5.6, 0.5, -2.6], [0.6, 0.5, 0.6]),
        ([-5.2, 0.6, 3.0], [0.7, 0.6, 0.7]),
        ([2.2, 0.45, 6.2], [0.5, 0.45, 0.5]),
    ];
    for (c, h) in boxes {
        push_box(&mut mesh, c, h);
    }
    let tex = WorldTexture::rgba8(2, 2, vec![200, 205, 210, 255].repeat(4));
    let batches = boxes
        .iter()
        .enumerate()
        .map(|(i, _)| gwe_render::MaterialBatch {
            index_start: (i * 36) as u32,
            index_count: 36,
            texture: 0,
            ..Default::default()
        })
        .collect();
    (mesh, vec![tex], batches)
}

fn new_renderer(device: Arc<dyn Device>) -> Renderer {
    new_renderer_with(device, true)
}

/// Creates the demo renderer in HDR (`true`: `Rgba16Float` scene targets +
/// tone mapping in the Composite pass) or legacy (`false`: tone mapping
/// inside the scene shaders) mode.
fn new_renderer_with(device: Arc<dyn Device>, hdr: bool) -> Renderer {
    let mut r = Renderer::new(
        device,
        RendererConfig {
            width: WIDTH,
            height: HEIGHT,
            surface_format: None,
            hdr,
        },
    )
    .expect("renderer");
    let (mesh, textures, batches) = demo_world();
    r.set_world_batches(&mesh, &textures, &batches)
        .expect("world upload");
    r
}

struct ConfigRun {
    name: String,
    cpu_ms: f64,
    encode_ms: f64,
    draw_calls: f64,
    shadow_dc: u32,
    shadow_passes: u32,
    shadow_tris: u64,
    /// (view, pass, avg_ms, p95_ms, count)
    gpu: Vec<(String, &'static str, f64, f64, u64)>,
}

fn run_config(device: Arc<dyn Device>, name: &str, settings: ShadowSettings, frames: u32) -> ConfigRun {
    let mut r = new_renderer(device.clone());
    let base_stats = r.stats();
    let base_frames = base_stats.frames;
    let base_cpu = base_stats.avg_frame_cpu_ms * base_stats.frames as f64;
    let base_enc = base_stats.avg_encode_cpu_ms * base_stats.frames as f64;
    r.set_shadows(settings);
    // Warm-up (shader/ pipeline caches, shadow map allocation, GPU timer ring).
    render_frames(&mut r, &*device, 4);
    let start_stats = r.stats();
    let start_frames = start_stats.frames;
    let start_cpu = start_stats.avg_frame_cpu_ms * start_stats.frames as f64;
    let start_enc = start_stats.avg_encode_cpu_ms * start_stats.frames as f64;
    let _ = (base_stats, base_frames, base_cpu, base_enc);
    for _ in 0..frames {
        r.frame(None).expect("frame");
        device.poll(false);
    }
    device.poll(true);
    let end = r.stats();
    let df = (end.frames - start_frames).max(1) as f64;
    let cpu_ms = (end.avg_frame_cpu_ms * end.frames as f64 - start_cpu) / df;
    let encode_ms = (end.avg_encode_cpu_ms * end.frames as f64 - start_enc) / df;
    let shadow = r.shadow_frame_stat();
    let mut gpu: Vec<(String, &'static str, f64, f64, u64)> = r
        .gpu_stats()
        .into_iter()
        .map(|g| (g.view, g.pass, g.avg_ms, g.p95_ms, g.count))
        .collect();
    gpu.sort_by(|a, b| (a.0.as_str(), a.1).cmp(&(b.0.as_str(), b.1)));
    ConfigRun {
        name: name.to_string(),
        cpu_ms,
        encode_ms,
        draw_calls: end.avg_draw_calls,
        shadow_dc: shadow.draw_calls,
        shadow_passes: shadow.passes,
        shadow_tris: shadow.triangles,
        gpu,
    }
}

fn main() {
    gwe_profiler::init(ProfileConfig {
        mode: ProfileMode::Metrics,
        ..Default::default()
    });
    let out_dir = std::env::args()
        .nth(1)
        .or_else(|| std::env::var("PI_SCRATCH_DIR").ok())
        .unwrap_or_else(|| ".".to_string());
    std::fs::create_dir_all(&out_dir).expect("create out dir");

    let instance = WgpuInstance::new().expect("wgpu instance");
    let device: Arc<dyn Device> = Arc::from(
        instance
            .open_device(None, &DeviceDesc::default())
            .expect("open device"),
    );
    let info = device.adapter_info();
    println!("adapter: {} | {} | {}", info.name, info.backend, info.driver);
    println!("gpu timestamps: {}", device.capabilities().gpu_timestamps);

    let mut failures: Vec<String> = Vec::new();
    macro_rules! check {
        ($cond:expr, $($msg:tt)+) => {
            if !$cond {
                failures.push(format!($($msg)+));
            }
        };
    }

    // ---------------------------------------------------------------------
    // 0. HDR pipeline (Rgba16Float scene targets + tone map in Composite) vs
    //    legacy in-shader tone mapping: must agree within float16 rounding.
    // ---------------------------------------------------------------------
    let mut r_legacy = new_renderer_with(device.clone(), false);
    let leg = capture(&mut r_legacy, &*device, 4);
    let mut r_hdr = new_renderer_with(device.clone(), true);
    let hdr_img = capture(&mut r_hdr, &*device, 4);
    let mut max_diff = 0i32;
    let mut diff_px = 0u32;
    for (a, b) in hdr_img.chunks_exact(4).zip(leg.chunks_exact(4)) {
        let mut any = false;
        for c in 0..3 {
            let d = (a[c] as i32 - b[c] as i32).abs();
            max_diff = max_diff.max(d);
            any |= d > 0;
        }
        if any {
            diff_px += 1;
        }
    }
    let hdr_stats = stats(&hdr_img);
    println!(
        "\n[hdr vs legacy] 1280x720: max channel diff {max_diff}, differing pixels {diff_px} | hdr mean lum {:.4} rgb [{:.4}, {:.4}, {:.4}]",
        hdr_stats.mean_lum, hdr_stats.mean_rgb[0], hdr_stats.mean_rgb[1], hdr_stats.mean_rgb[2]
    );
    check!(
        max_diff <= 1,
        "HDR and legacy tone mapping must agree within float16 rounding (max diff {max_diff})"
    );

    // ---------------------------------------------------------------------
    // 1. Shadows off vs on (2048, 2 cascades) + secondary view insets
    // ---------------------------------------------------------------------
    let mut r = new_renderer(device.clone());
    let baseline = capture(&mut r, &*device, 4);
    save_png(&format!("{out_dir}/w11_shadow_off.png"), WIDTH, HEIGHT, &baseline)
        .expect("save off png");

    // Tonemap default / explicit None+1.0 must be byte-identical to baseline.
    r.set_tonemap(TonemapSettings::default());
    let tonemap_none_default = capture(&mut r, &*device, 3);
    check!(
        tonemap_none_default == baseline,
        "tonemap default must be byte-identical to baseline ({} diffs)",
        compare(&baseline, &tonemap_none_default).pixels
            - compare(&baseline, &tonemap_none_default).identical
    );
    r.set_tonemap(TonemapSettings {
        exposure: 1.0,
        mode: TonemapMode::None,
    });
    let tonemap_none = capture(&mut r, &*device, 3);
    check!(
        tonemap_none == baseline,
        "tonemap None/exposure=1 must be byte-identical to baseline"
    );

    let shadow_on_settings = ShadowSettings {
        enabled: true,
        resolution: 2048,
        cascades: 2,
        ..ShadowSettings::default()
    };
    r.set_shadows(shadow_on_settings);
    let on = capture(&mut r, &*device, 4);
    save_png(&format!("{out_dir}/w11_shadow_on.png"), WIDTH, HEIGHT, &on)
        .expect("save on png");
    let cmp = compare(&baseline, &on);
    let shadow_stat = r.shadow_frame_stat();
    println!(
        "\n[shadows off vs on 2048x2] pixels {} identical {} ({:.1}%) darkened {} brightened {} mean darkening {:.1}% max darken {:.3} max brighten {:.4}",
        cmp.pixels,
        cmp.identical,
        100.0 * cmp.identical as f64 / cmp.pixels as f64,
        cmp.darkened,
        cmp.brightened,
        100.0 * cmp.mean_darkening,
        cmp.max_darken,
        cmp.max_brighten
    );
    println!(
        "[shadow frame stat] enabled {} cascades {} passes {} draw_calls {} triangles {}",
        shadow_stat.enabled,
        shadow_stat.cascades,
        shadow_stat.passes,
        shadow_stat.draw_calls,
        shadow_stat.triangles
    );
    check!(cmp.darkened > 2000, "shadows must darken a visible area (got {} px)", cmp.darkened);
    check!(cmp.brightened == 0, "shadows must never brighten pixels (got {} px, max {:.4})", cmp.brightened, cmp.max_brighten);
    check!(
        cmp.mean_darkening >= 0.25,
        "shadowed pixels should be >= 25% darker (got {:.1}%)",
        100.0 * cmp.mean_darkening
    );
    check!(
        cmp.identical as f64 / cmp.pixels as f64 > 0.5,
        "outside shadows the image must stay unchanged ({:.1}% identical)",
        100.0 * cmp.identical as f64 / cmp.pixels as f64
    );
    // Secondary views composited into Primary: ScopeLens inset at top-right
    // (280x280 at sw-308, 28), RearView inset at bottom-left (256x144 at 28, sh-172).
    let scope_cmp = compare_rect(&baseline, &on, WIDTH - 308, 28, WIDTH - 28, 308);
    let rear_cmp = compare_rect(&baseline, &on, 28, HEIGHT - 172, 284, HEIGHT - 28);
    println!(
        "[secondary views] ScopeLens inset: darkened {} (mean {:.1}%) brightened {} | RearView inset: darkened {} (mean {:.1}%) brightened {}",
        scope_cmp.darkened,
        100.0 * scope_cmp.mean_darkening,
        scope_cmp.brightened,
        rear_cmp.darkened,
        100.0 * rear_cmp.mean_darkening,
        rear_cmp.brightened
    );
    check!(
        scope_cmp.darkened > 200 && scope_cmp.brightened == 0,
        "ScopeLens view must have its own shadows (darkened {} brightened {})",
        scope_cmp.darkened,
        scope_cmp.brightened
    );
    check!(
        rear_cmp.darkened > 100 && rear_cmp.brightened == 0,
        "RearView must have its own shadows (darkened {} brightened {})",
        rear_cmp.darkened,
        rear_cmp.brightened
    );

    // 3 cascades + 5x5 PCF screenshots.
    r.set_shadows(ShadowSettings {
        enabled: true,
        resolution: 2048,
        cascades: 3,
        ..ShadowSettings::default()
    });
    let on_3casc = capture(&mut r, &*device, 4);
    save_png(
        &format!("{out_dir}/w11_shadow_on_3casc.png"),
        WIDTH,
        HEIGHT,
        &on_3casc,
    )
    .expect("save 3casc png");
    let cmp_3 = compare(&baseline, &on_3casc);
    check!(
        cmp_3.darkened > 2000 && cmp_3.brightened == 0,
        "3 cascades must darken without brightening (dark {} bright {})",
        cmp_3.darkened,
        cmp_3.brightened
    );
    r.set_shadows(ShadowSettings {
        enabled: true,
        resolution: 2048,
        cascades: 2,
        pcf_radius: 2,
        ..ShadowSettings::default()
    });
    let on_pcf5 = capture(&mut r, &*device, 4);
    save_png(
        &format!("{out_dir}/w11_shadow_on_pcf5.png"),
        WIDTH,
        HEIGHT,
        &on_pcf5,
    )
    .expect("save pcf5 png");
    let cmp_pcf = compare(&baseline, &on_pcf5);
    let soft_edges = compare(&on, &on_pcf5);
    println!(
        "[pcf 3x3 vs 5x5] 5x5 darkened {} mean {:.1}% | diff vs 3x3: {} px changed ({} darker, {} brighter)",
        cmp_pcf.darkened,
        100.0 * cmp_pcf.mean_darkening,
        soft_edges.darkened + soft_edges.brightened,
        soft_edges.darkened,
        soft_edges.brightened
    );
    check!(cmp_pcf.darkened > 2000, "5x5 PCF shadow still darkens ground");
    check!(
        soft_edges.darkened + soft_edges.brightened > 200,
        "5x5 PCF must soften the shadow edge compared to 3x3"
    );

    // Disable shadows again: must return to the baseline image.
    r.set_shadows(ShadowSettings::default());
    let off_again = capture(&mut r, &*device, 4);
    check!(
        off_again == baseline,
        "disabling shadows must restore the baseline image (differing px {})",
        compare(&baseline, &off_again).pixels - compare(&baseline, &off_again).identical
    );

    // ---------------------------------------------------------------------
    // 2. Exposure / tone mapping on the shadowed image
    // ---------------------------------------------------------------------
    r.set_shadows(shadow_on_settings);
    let shadows_on = capture(&mut r, &*device, 4);
    let base_stats = stats(&shadows_on);
    println!(
        "\n[tonemap] shadows-on baseline: mean lum {:.4} std {:.4} rgb {:?}",
        base_stats.mean_lum, base_stats.std_lum, base_stats.mean_rgb
    );
    let tonemap_cases: [(&str, TonemapSettings, &str); 4] = [
        (
            "w11_tonemap_none.png",
            TonemapSettings {
                exposure: 1.0,
                mode: TonemapMode::None,
            },
            "none e1.0",
        ),
        (
            "w11_tonemap_reinhard.png",
            TonemapSettings {
                exposure: 1.0,
                mode: TonemapMode::Reinhard,
            },
            "reinhard e1.0",
        ),
        (
            "w11_tonemap_aces.png",
            TonemapSettings {
                exposure: 1.0,
                mode: TonemapMode::Aces,
            },
            "aces e1.0",
        ),
        (
            "w11_tonemap_aces_exp15.png",
            TonemapSettings {
                exposure: 1.5,
                mode: TonemapMode::Aces,
            },
            "aces e1.5",
        ),
    ];
    let mut saved: Vec<(&str, Vec<u8>)> = Vec::new();
    for (file, settings, label) in tonemap_cases {
        r.set_tonemap(settings);
        let img = capture(&mut r, &*device, 3);
        save_png(&format!("{out_dir}/{file}"), WIDTH, HEIGHT, &img).expect("save tonemap png");
        let s = stats(&img);
        println!(
            "  {label:<12} mean lum {:.4} std {:.4} rgb [{:.4}, {:.4}, {:.4}]",
            s.mean_lum, s.std_lum, s.mean_rgb[0], s.mean_rgb[1], s.mean_rgb[2]
        );
        saved.push((label, img));
    }
    let none_img = &saved[0].1;
    let rein_img = &saved[1].1;
    let aces_img = &saved[2].1;
    let aces15_img = &saved[3].1;
    check!(
        *none_img == shadows_on,
        "tonemap None/exposure=1 over the shadowed scene must equal the baseline"
    );
    let s_rein = stats(rein_img);
    let s_aces = stats(aces_img);
    let s_aces15 = stats(aces15_img);
    check!(
        compare(&shadows_on, rein_img).darkened + compare(&shadows_on, rein_img).brightened > 10000,
        "Reinhard must change the image"
    );
    check!(
        s_rein.mean_lum < base_stats.mean_lum,
        "Reinhard should make the image darker on average ({:.4} vs {:.4})",
        s_rein.mean_lum,
        base_stats.mean_lum
    );
    check!(
        compare(&shadows_on, aces_img).darkened + compare(&shadows_on, aces_img).brightened > 10000,
        "ACES must change the image"
    );
    check!(
        (s_aces.mean_lum - base_stats.mean_lum).abs() > 1e-3,
        "ACES must shift the mean luminance"
    );
    check!(
        s_aces15.mean_lum > s_aces.mean_lum,
        "ACES exposure 1.5 must be brighter than exposure 1.0 ({:.4} vs {:.4})",
        s_aces15.mean_lum,
        s_aces.mean_lum
    );

    // ---------------------------------------------------------------------
    // 3. Metrics table: 1024 vs 2048, 2 vs 3 cascades (60 frames each)
    // ---------------------------------------------------------------------
    println!("\n[metrics] 60 frames per configuration (1280x720, 3 views):");
    println!(
        "{:<22} {:>8} {:>9} {:>8} {:>6} {:>7} {:>9} | GPU avg ms per view (Shadow / Scene / Composite)",
        "config", "CPU ms", "encode ms", "draws", "sPass", "sDraws", "sTris"
    );
    let configs: [(&str, ShadowSettings); 5] = [
        ("off", ShadowSettings::default()),
        (
            "1024 r2c",
            ShadowSettings {
                enabled: true,
                resolution: 1024,
                cascades: 2,
                ..ShadowSettings::default()
            },
        ),
        (
            "2048 r2c",
            ShadowSettings {
                enabled: true,
                resolution: 2048,
                cascades: 2,
                ..ShadowSettings::default()
            },
        ),
        (
            "2048 r3c",
            ShadowSettings {
                enabled: true,
                resolution: 2048,
                cascades: 3,
                ..ShadowSettings::default()
            },
        ),
        (
            "1024 r3c",
            ShadowSettings {
                enabled: true,
                resolution: 1024,
                cascades: 3,
                ..ShadowSettings::default()
            },
        ),
    ];
    let mut runs: Vec<ConfigRun> = Vec::new();
    for (name, settings) in configs {
        let run = run_config(device.clone(), name, settings, 60);
        println!(
            "{:<22} {:>8.3} {:>9.3} {:>8.1} {:>6} {:>7} {:>9}",
            run.name,
            run.cpu_ms,
            run.encode_ms,
            run.draw_calls,
            run.shadow_passes,
            run.shadow_dc,
            run.shadow_tris
        );
        for (view, pass, avg, p95, count) in &run.gpu {
            println!(
                "    {:<10} {:<11} avg {:>7.4} ms  p95 {:>7.4} ms  ({} samples)",
                view, pass, avg, p95, count
            );
        }
        runs.push(run);
    }
    for run in &runs {
        if run.name.starts_with("2048 r3c") || run.name.starts_with("1024 r2c") {
            let has_shadow_primary = run
                .gpu
                .iter()
                .any(|(v, p, _, _, c)| v == "Primary" && *p == "Shadow" && *c > 0);
            let has_shadow_rear = run
                .gpu
                .iter()
                .any(|(v, p, _, _, c)| v == "RearView" && *p == "Shadow" && *c > 0);
            check!(
                has_shadow_primary,
                "{}: Primary GPU Shadow pass must be timed",
                run.name
            );
            check!(
                has_shadow_rear,
                "{}: RearView GPU Shadow pass must be timed (frame_interval 2)",
                run.name
            );
            check!(
                run.shadow_passes >= run.shadow_dc.min(1) && run.shadow_dc > 0,
                "{}: shadow draw calls must be counted ({})",
                run.name,
                run.shadow_dc
            );
        }
    }
    // Off config must report no shadow passes and no GPU Shadow slots.
    let off_run = runs.iter().find(|r| r.name == "off").expect("off run");
    check!(
        off_run.shadow_passes == 0 && off_run.shadow_dc == 0,
        "disabled shadows must record 0 shadow passes/draws"
    );
    check!(
        !off_run.gpu.iter().any(|(_, p, _, _, _)| *p == "Shadow"),
        "disabled shadows must not report GPU Shadow slots"
    );

    if failures.is_empty() {
        println!("\nshadow_demo: all checks passed");
    } else {
        println!("\nshadow_demo: FAILED checks:");
        for f in &failures {
            println!("  - {f}");
        }
        std::process::exit(1);
    }
}
