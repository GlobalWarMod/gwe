//! Parallel vs sequential view command encoding benchmark.
//!
//! Measures `Renderer::frame` CPU encode time with `set_parallel_encoding`
//! disabled (views encoded one after another on the calling thread) and
//! enabled (one worker per view in the dedicated `encode_pool`, i.e. at most
//! 3 threads for Primary / ScopeLens / RearView) on two workloads:
//!  * the procedural test scene (10 object draws per view);
//!  * a synthetic world of 160 material batches (160 draws per view).
//!
//! Usage: `cargo run --release -p gwe-render --example encode_parallel`

use std::sync::Arc;

use gwe_profiler::{ProfileConfig, ProfileMode};
use gwe_render::{MaterialBatch, Renderer, RendererConfig, WorldMesh, WorldTexture};
use gwe_rhi::{Device, DeviceDesc, RhiInstance};
use gwe_rhi_wgpu::WgpuInstance;

fn make_world(cols: u32, rows: u32, label: &str) -> (WorldMesh, WorldTexture, Vec<MaterialBatch>) {
    // `cols` x `rows` grid of quads (two triangles each) at y = 0.5, x/z in
    // [-3, 3], facing +Y; every quad is its own material batch.
    let _ = label;
    let mut vertices = Vec::with_capacity((cols * rows * 4 * 10) as usize);
    let mut indices = Vec::with_capacity((cols * rows * 6) as usize);
    let mut batches = Vec::with_capacity((cols * rows) as usize);
    let dx = 6.0 / cols as f32;
    let dz = 6.0 / rows as f32;
    for r in 0..rows {
        for c in 0..cols {
            let x0 = -3.0 + c as f32 * dx;
            let z0 = -3.0 + r as f32 * dz;
            let x1 = x0 + dx;
            let z1 = z0 + dz;
            let y = 0.5;
            let base = (vertices.len() / 10) as u32;
            let corners = [
                ([x0, y, z0], [0.0, 0.0]),
                ([x1, y, z0], [1.0, 0.0]),
                ([x1, y, z1], [1.0, 1.0]),
                ([x0, y, z1], [0.0, 1.0]),
            ];
            for (p, uv) in corners {
                vertices.extend_from_slice(&[
                    p[0], p[1], p[2], uv[0], uv[1], 0.0, 1.0, 0.0, 0.0, 0.0,
                ]);
            }
            let start = indices.len() as u32;
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
            batches.push(MaterialBatch {
                index_start: start,
                index_count: 6,
                texture: 0,
                ..Default::default()
            });
        }
    }
    let tex = WorldTexture::rgba8(4, 4, vec![180u8; 4 * 4 * 4]);
    (WorldMesh { vertices, indices }, tex, batches)
}

struct Timing {
    cpu_ms: f64,
    encode_ms: f64,
    total_view_ms: f64,
    draw_calls: f64,
}

fn measure(device: &dyn Device, renderer: &mut Renderer, parallel: bool) -> Timing {
    renderer.set_parallel_encoding(parallel);
    for _ in 0..5 {
        renderer.frame(None).expect("frame");
    }
    device.poll(true);
    let frames = 40u32;
    let mut cpu = 0.0;
    let mut enc = 0.0;
    let mut work = 0.0;
    let mut draws = 0u64;
    for _ in 0..frames {
        let r = renderer.frame(None).expect("frame");
        cpu += r.cpu_ms;
        enc += r.encode_cpu_ms;
        work += r
            .views
            .iter()
            .filter(|v| v.rendered)
            .map(|v| v.build_ms + v.encode_ms)
            .sum::<f64>();
        draws += r.draw_calls as u64;
        device.poll(false);
    }
    device.poll(true);
    Timing {
        cpu_ms: cpu / frames as f64,
        encode_ms: enc / frames as f64,
        total_view_ms: work / frames as f64,
        draw_calls: draws as f64 / frames as f64,
    }
}

fn main() {
    gwe_profiler::init(ProfileConfig {
        mode: ProfileMode::Metrics,
        ..Default::default()
    });
    let instance = WgpuInstance::new().expect("wgpu instance");
    let device: Arc<dyn Device> = Arc::from(
        instance
            .open_device(None, &DeviceDesc::default())
            .expect("open device"),
    );
    {
        let info = device.adapter_info();
        println!("adapter: {} | {} | {}", info.name, info.backend, info.driver);
    }
    let mut renderer = Renderer::new(
        device.clone(),
        RendererConfig {
            width: 1280,
            height: 720,
            surface_format: None,
            hdr: true,
        },
    )
    .expect("renderer");
    // Force all three views due on every frame for a steady comparison.
    for v in renderer.views_mut() {
        v.frame_interval = 1;
        v.priority = gwe_render::ViewPriority::Critical;
    }

    println!(
        "\n{:<22} {:<8} {:>12} {:>14} {:>14} {:>11}",
        "workload", "mode", "frame CPU ms", "encode ms", "sum views ms", "draw calls"
    );

    let light_par = measure(&*device, &mut renderer, true);
    let light_seq = measure(&*device, &mut renderer, false);
    for (name, t) in [("sequential", &light_seq), ("parallel", &light_par)] {
        println!(
            "{:<22} {:<8} {:>12.4} {:>14.4} {:>14.4} {:>11.1}",
            "test scene", name, t.cpu_ms, t.encode_ms, t.total_view_ms, t.draw_calls
        );
    }
    println!(
        "  test scene encode speedup (sum views / encode): {:.2}x",
        light_seq.total_view_ms / light_par.encode_ms.max(1e-9)
    );

    for (cols, rows, label) in [(16u32, 10u32, "world 160 batches"), (40, 25, "world 1000 batches")] {
        let (mesh, tex, batches) = make_world(cols, rows, label);
        let stats = renderer
            .set_world_batches(&mesh, std::slice::from_ref(&tex), &batches)
            .expect("world upload");
        println!(
            "\n{}: {} vertices, {} batches, {} triangles",
            label, stats.vertices, stats.batches, stats.triangles
        );
        let par = measure(&*device, &mut renderer, true);
        let seq = measure(&*device, &mut renderer, false);
        for (name, t) in [("sequential", &seq), ("parallel", &par)] {
            println!(
                "{:<22} {:<8} {:>12.4} {:>14.4} {:>14.4} {:>11.1}",
                label, name, t.cpu_ms, t.encode_ms, t.total_view_ms, t.draw_calls
            );
        }
        println!(
            "  {} encode speedup (sum views / encode): {:.2}x",
            label,
            seq.total_view_ms / par.encode_ms.max(1e-9)
        );
    }
}
