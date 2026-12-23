//! Skinned instancing benchmark: measures CPU update time, frame CPU time,
//! draw calls and GPU Scene pass time for the batched skinned path
//! (`Renderer::set_skinned_batch`, ONE draw call for all instances) at 200 and
//! 1000 instances, and compares with the legacy per-instance path
//! (`Renderer::set_skinned_instances`) at 200 instances.
//!
//! Usage: `cargo run --release -p gwe-render --example skinned_bench`

use std::sync::Arc;
use std::time::Instant;

use glam::{Mat4, Vec3};
use gwe_profiler::{ProfileConfig, ProfileMode};
use gwe_render::{
    Renderer, RendererConfig, SkinnedInstance, SkinnedMesh, SkinnedVertex, WorldTexture,
};
use gwe_rhi::{Device, DeviceDesc, RhiInstance};
use gwe_rhi_wgpu::WgpuInstance;

const BONES: u32 = 32;

fn make_mesh() -> SkinnedMesh {
    // Quad in the YZ plane facing +X (toward the default Primary camera).
    let corners = [
        (-1.0f32, -1.0f32, 0.0f32, 1.0f32),
        (-1.0, 1.0, 0.0, 0.0),
        (1.0, 1.0, 1.0, 0.0),
        (1.0, -1.0, 1.0, 1.0),
    ];
    let mut vertices = Vec::with_capacity(4);
    for (y, z, u, v) in corners {
        vertices.push(SkinnedVertex {
            position: [0.0, y, z],
            uv: [u, v],
            normal: [1.0, 0.0, 0.0],
            bones: [0, 1, 2, 3],
            weights: [1.0, 0.0, 0.0, 0.0],
        });
    }
    SkinnedMesh {
        vertices,
        indices: vec![0, 1, 2, 0, 2, 3],
        bone_count: BONES,
    }
}

fn make_texture() -> WorldTexture {
    let size = 8u32;
    let mut rgba8 = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let c = (((x + y) % 2) * 120 + 80) as u8;
            rgba8.extend_from_slice(&[c, c.saturating_add(40), c, 255]);
        }
    }
    WorldTexture {
        width: size,
        height: size,
        rgba8,
    }
}

struct CaseData {
    skins: Vec<Vec<Mat4>>,
    models: Vec<Mat4>,
    tints: Vec<[f32; 4]>,
}

fn make_case(n: usize) -> CaseData {
    let side = (n as f32).sqrt().ceil().max(1.0);
    let spacing = 4.0 / side;
    let mut skins = Vec::with_capacity(n);
    let mut models = Vec::with_capacity(n);
    let mut tints = Vec::with_capacity(n);
    for i in 0..n {
        let gx = (i as f32 % side) - side * 0.5;
        let gz = (i as f32 / side).floor() - side * 0.5;
        let pos = Vec3::new(0.15 * (i as f32 % 3.0), 1.2 + gz * spacing, gx * spacing);
        let scale = 0.09;
        models.push(Mat4::from_translation(pos) * Mat4::from_scale(Vec3::splat(scale)));
        tints.push([
            0.55 + 0.4 * ((i % 7) as f32 / 7.0),
            0.7,
            0.85,
            1.0,
        ]);
        // A real skeleton palette has 32 matrices; identity is fine for cost.
        skins.push(vec![Mat4::IDENTITY; BONES as usize]);
    }
    CaseData {
        skins,
        models,
        tints,
    }
}

fn instances_for<'a>(case: &'a CaseData) -> Vec<SkinnedInstance<'a>> {
    (0..case.models.len())
        .map(|i| SkinnedInstance {
            model: case.models[i],
            tint: case.tints[i],
            skin: case.skins[i].as_slice(),
        })
        .collect()
}

struct Measure {
    update_ms: f64,
    frame_cpu_ms: f64,
    encode_ms: f64,
    draw_calls: f64,
    scene_gpu_ms: f64,
}

fn upload_instances(renderer: &mut Renderer, instances: &[SkinnedInstance<'_>], batched: bool) {
    if batched {
        renderer.set_skinned_batch(instances).expect("batch");
    } else {
        renderer.set_skinned_instances(instances).expect("legacy");
    }
}

fn run_case(device: Arc<dyn Device>, case: &CaseData, batched: bool) -> Measure {
    let mut renderer = Renderer::new(
        device.clone(),
        RendererConfig {
            width: 1280,
            height: 720,
            surface_format: None,
        },
    )
    .expect("renderer");
    renderer
        .set_skinned_mesh(&make_mesh(), &make_texture())
        .expect("skinned mesh");
    let instances = instances_for(case);
    // Warm-up: allocate/grow persistent buffers and bind groups.
    for _ in 0..4 {
        upload_instances(&mut renderer, &instances, batched);
        renderer.frame(None).expect("frame");
    }
    device.poll(true);

    // CPU update cost (staging memcpy + storage buffer upload).
    let update_iters = 30u32;
    let t0 = Instant::now();
    for _ in 0..update_iters {
        upload_instances(&mut renderer, &instances, batched);
    }
    let update_ms = t0.elapsed().as_secs_f64() * 1000.0 / update_iters as f64;

    // Frames: 50 frames so the 16-frame GPU timestamp ring yields samples.
    let frames = 50u32;
    let mut cpu_sum = 0.0;
    let mut enc_sum = 0.0;
    let mut draws_sum = 0u64;
    for _ in 0..frames {
        upload_instances(&mut renderer, &instances, batched);
        let report = renderer.frame(None).expect("frame");
        cpu_sum += report.cpu_ms;
        enc_sum += report.encode_cpu_ms;
        draws_sum += report.draw_calls as u64;
        device.poll(false);
    }
    device.poll(true);
    let scene_gpu_ms = renderer
        .gpu_stats()
        .iter()
        .filter(|g| g.view == "Primary" && g.pass == "Scene")
        .map(|g| g.avg_ms)
        .next()
        .unwrap_or(0.0);
    // Release the per-case GPU resources before the next case.
    drop(renderer);
    Measure {
        update_ms,
        frame_cpu_ms: cpu_sum / frames as f64,
        encode_ms: enc_sum / frames as f64,
        draw_calls: draws_sum as f64 / frames as f64,
        scene_gpu_ms,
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
    let mesh = make_mesh();
    println!(
        "mesh: {} vertices, {} triangles, {} bones (identity palettes)",
        mesh.vertices.len(),
        mesh.triangle_count(),
        mesh.bone_count
    );

    println!(
        "\n{:<9} {:<7} {:>10} {:>15} {:>11} {:>11} {:>13}",
        "instances", "path", "update ms", "frame CPU ms", "encode ms", "draw calls", "GPU Scene ms"
    );
    for &n in &[200usize, 1000] {
        let case = make_case(n);
        let m = run_case(device.clone(), &case, true);
        println!(
            "{:<9} {:<7} {:>10.4} {:>15.4} {:>11.4} {:>11.1} {:>13.4}",
            n, "batch", m.update_ms, m.frame_cpu_ms, m.encode_ms, m.draw_calls, m.scene_gpu_ms
        );
        if n == 200 {
            let legacy = run_case(device.clone(), &case, false);
            println!(
                "{:<9} {:<7} {:>10.4} {:>15.4} {:>11.4} {:>11.1} {:>13.4}",
                n,
                "legacy",
                legacy.update_ms,
                legacy.frame_cpu_ms,
                legacy.encode_ms,
                legacy.draw_calls,
                legacy.scene_gpu_ms
            );
        }
    }
}
