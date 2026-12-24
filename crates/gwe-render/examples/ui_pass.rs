//! UI pass smoke test / visual example: renders the procedural test scene
//! with a UI overlay (opaque and translucent colored quads, a checker texture
//! quad, an alpha texture quad and a scissor-clipped pair of quads), saves the
//! Primary target as PNG, checks the pixels of each UI element and prints
//! frame / UI draw-call / GPU pass metrics.
//!
//! Usage: `cargo run -p gwe-render --example ui_pass [-- <out.png>]`

use std::ops::Range;
use std::sync::Arc;

use gwe_profiler::{ProfileConfig, ProfileMode};
use gwe_render::{Renderer, RendererConfig, UiBatch, UiClip, UiFrame, UiVertex, WorldTexture};
use gwe_rhi::{Device, DeviceDesc, RhiInstance};
use gwe_rhi_wgpu::WgpuInstance;

fn t(mode: ProfileMode) {
    gwe_profiler::init(ProfileConfig {
        mode,
        ..Default::default()
    });
}

fn solid_texture(width: u32, height: u32, rgba: [u8; 4]) -> WorldTexture {
    let mut rgba8 = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..width * height {
        rgba8.extend_from_slice(&rgba);
    }
    WorldTexture::rgba8(width, height, rgba8)
}

fn checker_texture(size: u32) -> WorldTexture {
    let mut rgba8 = Vec::with_capacity((size * size * 4) as usize);
    let cell = (size / 4).max(1);
    for y in 0..size {
        for x in 0..size {
            let light = ((x / cell) + (y / cell)) % 2 == 0;
            let c: [u8; 4] = if light {
                [240, 240, 240, 255]
            } else {
                [48, 64, 96, 255]
            };
            rgba8.extend_from_slice(&c);
        }
    }
    WorldTexture::rgba8(size, size, rgba8)
}

fn gradient_alpha_texture(size: u32) -> WorldTexture {
    // Green with alpha increasing from 0 at the top to 255 at the bottom.
    let mut rgba8 = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        let a = ((y * 255) / size.max(1)) as u8;
        for _ in 0..size {
            rgba8.extend_from_slice(&[0, 255, 0, a]);
        }
    }
    WorldTexture::rgba8(size, size, rgba8)
}

/// Pushes an axis-aligned quad; returns the index range it occupies.
fn push_quad(
    frame: &mut UiFrame,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    uv: [[f32; 2]; 2],
    color: [f32; 4],
) -> Range<u32> {
    let base = frame.vertices.len() as u32;
    let idx_start = frame.indices.len() as u32;
    let corners = [
        ([x, y], [uv[0][0], uv[0][1]]),
        ([x + w, y], [uv[1][0], uv[0][1]]),
        ([x + w, y + h], [uv[1][0], uv[1][1]]),
        ([x, y + h], [uv[0][0], uv[1][1]]),
    ];
    for (pos, uv) in corners {
        frame.vertices.push(UiVertex {
            pos,
            uv,
            color,
            radius: 0.0,
            mode: 0,
        });
    }
    frame
        .indices
        .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    idx_start..frame.indices.len() as u32
}
/// Pushes an axis-aligned rounded quad drawn by the UI SDF branch
/// (`mode = UI_MODE_SDF`, `radius` in pixels); returns its index range.
fn push_rounded_quad(
    frame: &mut UiFrame,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    uv: [[f32; 2]; 2],
    color: [f32; 4],
    radius: f32,
) -> Range<u32> {
    let base = frame.vertices.len() as u32;
    let idx_start = frame.indices.len() as u32;
    let corners = [
        ([x, y], [uv[0][0], uv[0][1]]),
        ([x + w, y], [uv[1][0], uv[0][1]]),
        ([x + w, y + h], [uv[1][0], uv[1][1]]),
        ([x, y + h], [uv[0][0], uv[1][1]]),
    ];
    for (pos, uv) in corners {
        frame.vertices.push(UiVertex {
            pos,
            uv,
            color,
            radius,
            mode: gwe_render::UI_MODE_SDF,
        });
    }
    frame
        .indices
        .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    idx_start..frame.indices.len() as u32
}

fn save_png(path: &str, width: u32, height: u32, data: &[u8]) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| format!("create {path}: {e}"))?;
    let mut encoder = png::Encoder::new(file, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(data).map_err(|e| e.to_string())
}

fn pixel(data: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let off = ((y * width + x) * 4) as usize;
    [data[off], data[off + 1], data[off + 2], data[off + 3]]
}

fn main() {
    t(ProfileMode::Metrics);
    let out_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "ui_pass.png".to_string());

    let instance = WgpuInstance::new().expect("wgpu instance");
    let device: Arc<dyn Device> = Arc::from(
        instance
            .open_device(None, &DeviceDesc::default())
            .expect("open device"),
    );
    let info = device.adapter_info();
    println!("adapter: {} | {} | {}", info.name, info.backend, info.driver);

    let width = 1280u32;
    let height = 720u32;
    let mut renderer = Renderer::new(
        device.clone(),
        RendererConfig {
            width,
            height,
            surface_format: None,
            hdr: true,
        },
    )
    .expect("renderer");

    // Textures: 0 = 1x1 white (solid color quads), 1 = checker, 2 = green alpha.
    renderer
        .set_ui_textures(vec![
            solid_texture(1, 1, [255, 255, 255, 255]),
            checker_texture(32),
            gradient_alpha_texture(16),
        ])
        .expect("ui textures");

    let white = [[0.0, 0.0], [1.0, 1.0]];
    let mut frame = UiFrame::default();

    // Unclipped layer (texture 0, one batch): dark panel + translucent red +
    // opaque blue + yellow quads behind the clip test.
    let panel_range = push_quad(&mut frame, 40.0, 40.0, 600.0, 360.0, white, [0.08, 0.08, 0.08, 1.0]);
    let _red = push_quad(&mut frame, 60.0, 60.0, 100.0, 100.0, white, [1.0, 0.0, 0.0, 0.5]);
    let _blue = push_quad(&mut frame, 180.0, 60.0, 100.0, 100.0, white, [0.0, 0.0, 1.0, 1.0]);
    let _solid_y = push_quad(&mut frame, 60.0, 300.0, 100.0, 80.0, white, [0.0, 0.0, 0.0, 1.0]);
    let _solid_y2 = push_quad(&mut frame, 220.0, 300.0, 100.0, 80.0, white, [0.0, 0.0, 0.0, 1.0]);
    // Rounded solid quad: SDF path (mode = 3, radius in pixels).
    let _rounded = push_rounded_quad(
        &mut frame,
        700.0,
        40.0,
        200.0,
        120.0,
        white,
        [0.0, 0.85, 0.1, 1.0],
        24.0,
    );
    let t0_end = frame.indices.len() as u32;

    // Texture 1 checker quad.
    let checker = push_quad(&mut frame, 60.0, 180.0, 128.0, 128.0, [[0.0, 0.0], [1.0, 1.0]], [1.0, 1.0, 1.0, 1.0]);
    let t1_start = checker.start;
    let t1_end = checker.end;

    // Texture 2 gradient-alpha quad (green fades from transparent to opaque).
    let grad = push_quad(&mut frame, 220.0, 180.0, 100.0, 100.0, [[0.0, 0.0], [1.0, 1.0]], [1.0, 1.0, 1.0, 1.0]);
    let t2_start = grad.start;
    let t2_end = grad.end;

    // Clipped layer (texture 0 again): two wide yellow quads that extend far
    // beyond their scissor rectangles; only the clip areas must be painted.
    let clip_a = push_quad(&mut frame, 50.0, 330.0, 400.0, 30.0, white, [1.0, 1.0, 0.0, 1.0]);
    let clip_b = push_quad(&mut frame, 50.0, 365.0, 400.0, 30.0, white, [1.0, 1.0, 0.0, 1.0]);
    let _ = panel_range;

    frame.batches = vec![
        UiBatch {
            index_range: 0..t0_end,
            texture: 0,
        },
        UiBatch {
            index_range: t1_start..t1_end,
            texture: 1,
        },
        UiBatch {
            index_range: t2_start..t2_end,
            texture: 2,
        },
        UiBatch {
            index_range: clip_a.start..clip_b.end,
            texture: 0,
        },
    ];
    frame.clips = vec![
        UiClip {
            // Visible x: 40..180, y: 320..380.
            rect: [40.0, 320.0, 140.0, 50.0],
            index_range: clip_a,
        },
        UiClip {
            // Visible x: 260..340, y: 390..420 (quad extends to 450).
            rect: [260.0, 360.0, 80.0, 40.0],
            index_range: clip_b,
        },
    ];
    frame
        .validate(3)
        .expect("ui frame must validate");
    let cmds = frame.plan_draws(width, height);
    println!(
        "ui frame: {} vertices, {} indices, {} batches, {} clips -> {} draw cmds",
        frame.vertices.len(),
        frame.indices.len(),
        frame.batches.len(),
        frame.clips.len(),
        cmds.len()
    );
    renderer.set_ui_frame(Some(frame)).expect("set ui frame");

    // Render 40 frames so the GPU timestamp ring (16 frames lag) harvests
    // several samples of the UI pass.
    let mut last_draw_calls = 0;
    let mut last_ui_draw_calls = 0;
    for _ in 0..40 {
        let report = renderer.frame(None).expect("frame");
        last_draw_calls = report.draw_calls;
        last_ui_draw_calls = report.ui_draw_calls;
        device.poll(false);
    }
    device.poll(true);

    let stats = renderer.stats();
    println!(
        "frame: avg CPU {:.3} ms | avg encode {:.3} ms | avg draw calls {:.1} | last frame {} draw calls ({} UI)",
        stats.avg_frame_cpu_ms, stats.avg_encode_cpu_ms, stats.avg_draw_calls,
        last_draw_calls, last_ui_draw_calls
    );
    for g in renderer.gpu_stats() {
        println!(
            "gpu pass {:<9} {:<11} count {:>2} avg {:.4} ms p95 {:.4} max {:.4}",
            g.view, g.pass, g.count, g.avg_ms, g.p95_ms, g.max_ms
        );
    }

    // Pixel checks on the Primary target.
    let data = device
        .read_texture(renderer.primary_texture())
        .expect("readback");
    save_png(&out_path, data.width, data.height, &data.data).expect("save png");
    println!("saved screenshot: {}", out_path);

    let mut failures: Vec<String> = Vec::new();
    macro_rules! expect {
        ($name:expr, $x:expr, $y:expr, |$p:ident| $cond:expr) => {{
            let $p = pixel(&data.data, data.width, $x, $y);
            println!("  check {:<32} ({:>4},{:>3}) = {:?}", $name, $x, $y, $p);
            if !($cond) {
                failures.push(format!("{} at ({},{}) = {:?}", $name, $x, $y, $p));
            }
        }};
    }
    // Dark panel (opaque over scene).
    expect!("panel dark", 500, 100, |p| p[0] < 40 && p[1] < 40 && p[2] < 40);
    // 50% red over ~0.08 panel => R ≈ 0.5 + 0.04 = 0.54 (~138); G/B stay dark.
    expect!("translucent red", 110, 110, |p| p[0] > 100 && p[0] < 180 && p[1] < 50);
    // Opaque blue.
    expect!("opaque blue", 230, 110, |p| p[0] < 20 && p[1] < 20 && p[2] > 230);
    // Checker quad: must contain both light and dark cells.
    let c1 = pixel(&data.data, data.width, 70, 195);
    let c2 = pixel(&data.data, data.width, 120, 195);
    let c3 = pixel(&data.data, data.width, 70, 260);
    println!("  check checker samples = {:?} {:?} {:?}", c1, c2, c3);
    let light = c1.iter().take(3).all(|&v| v > 200)
        || c2.iter().take(3).all(|&v| v > 200)
        || c3.iter().take(3).all(|&v| v > 200);
    let dark = [c1, c2, c3]
        .iter()
        .any(|p| p[0] < 120 && p[1] < 120 && p[2] < 140);
    if !(light && dark) {
        failures.push(format!(
            "checker quad samples not distinct: {c1:?} {c2:?} {c3:?}"
        ));
    }
    // Gradient alpha greens: top (transparent) stays dark, bottom (opaque) green.
    expect!("gradient top transparent", 270, 185, |p| p[1] < 60);
    expect!("gradient bottom opaque green", 270, 275, |p| p[1] > 150 && p[0] < 40);
    // Clip A: visible at x=100, y=345; outside (x=200, y=345) is panel dark.
    expect!("clip A inside", 100, 345, |p| p[0] > 200 && p[1] > 200 && p[2] < 60);
    expect!("clip A outside dark", 200, 345, |p| p[0] < 40 && p[1] < 40 && p[2] < 40);
    // Clip B: visible at x=300, y=380; outside (x=400, y=380) is panel dark;
    // left of clip (x=100, y=380) is the black solid quad.
    expect!("clip B inside", 300, 380, |p| p[0] > 200 && p[1] > 200 && p[2] < 60);
    expect!("clip B right outside", 400, 380, |p| p[0] < 40 && p[1] < 40 && p[2] < 40);
    expect!("clip B left outside", 100, 380, |p| p[0] < 40 && p[1] < 40 && p[2] < 40);
    // Scene outside the UI panel is untouched (clear colour is (11, 15, 23)).
    // Scene outside the UI panel is untouched by the UI pass (the clear
    // colour is (11, 15, 23); with the default sky pass enabled the corner
    // shows sky instead, never a UI colour).
    expect!("scene untouched corner", 1100, 620, |p| p[2] > 15 || p[0] > 15);
    // SDF rounded quad (mode = 3, radius 24): centre is opaque green while the
    // bounding-box corner is cut away (not green).
    expect!("sdf rounded centre", 800, 100, |p| p[1] > 200 && p[0] < 40 && p[2] < 40);
    expect!("sdf rounded corner cut", 701, 41, |p| !(p[1] > 180 && p[0] < 40 && p[2] < 40));

    if failures.is_empty() {
        println!("ui_pass: all pixel checks passed");
    } else {
        println!("ui_pass: FAILED checks:");
        for f in &failures {
            println!("  - {f}");
        }
        std::process::exit(1);
    }
    // Keep clippy quiet about the helper.
    let _ = t;
}
