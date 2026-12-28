use glam::{Mat4, Vec3};
use gwe_render::*;
use gwe_rhi::{Device, DeviceDesc, RhiInstance};
use gwe_rhi_wgpu::WgpuInstance;
use std::sync::Arc;
use std::time::Instant;
fn ball(q: u32) -> SkinnedMesh {
    let mut m = SkinnedMesh {
        bone_count: 48,
        ..Default::default()
    };
    let w = 2 * q;
    let h = q + 1;
    for y in 0..=h {
        for x in 0..=w {
            let u = x as f32 / w as f32;
            let v = y as f32 / h as f32;
            let (s, c) = (std::f32::consts::TAU * u).sin_cos();
            let (t, r) = (std::f32::consts::PI * v).sin_cos();
            let b = (v * 44.) as u16;
            let normal = [t * c, r, t * s];
            m.vertices.push(SkinnedVertex {
                position: [normal[0] * 0.55, r, normal[2] * 0.55],
                normal,
                uv: [u, v],
                bones: [b, b + 1, b + 2, b + 3],
                weights: [0.4, 0.3, 0.2, 0.1],
            });
            if y < h && x < w {
                let a = y * (w + 1) + x;
                let j = a + w + 1;
                if y > 0 {
                    m.indices.extend_from_slice(&[a, a + 1, j]);
                }
                if y + 1 < h {
                    m.indices.extend_from_slice(&[a + 1, j + 1, j]);
                }
            }
        }
    }
    assert_eq!(m.indices.len(), (12 * q * q) as usize);
    m
}
fn quant(v: &[f64], p: usize) -> f64 {
    if v.is_empty() {
        return -1.;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    s[((s.len() * p + 99) / 100).saturating_sub(1)]
}
fn main() {
    gwe_profiler::set_mode(gwe_profiler::ProfileMode::Metrics);
    let i = WgpuInstance::new().unwrap();
    let dev: Arc<dyn Device> = Arc::from(i.open_device(None, &DeviceDesc::default()).unwrap());
    println!("GPU {:?}", dev.adapter_info());
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let w: u32 = args[0].parse().unwrap();
    let h = w * 9 / 16;
    let cfg = RendererConfig {
        width: w,
        height: h,
        surface_format: None,
        hdr: true,
    };
    let mut r = if args[1] == "one" {
        Renderer::new_primary(dev.clone(), cfg)
    } else {
        Renderer::new(dev.clone(), cfg)
    }
    .unwrap();
    r.set_test_scene_mode(TestSceneMode::Off);
    if args[2].starts_with("def") {
        r.set_deferred(true).unwrap();
    }
    for view in r.views_mut() {
        view.camera = Camera::look_at(Vec3::new(0., 0., 12.), Vec3::ZERO, 60.);
    }
    let tex = WorldTexture::rgba8(2, 2, [239u8, 159, 97, 255].repeat(4));
    println!("CAP {:?}", dev.capabilities().gpu_timestamps);
    println!(
        "TIMERS {} views {}",
        r.gpu_timers_enabled(),
        r.views().len()
    );
    for _ in 0..12 {
        r.frame(None).unwrap();
        dev.poll(false);
    }
    dev.poll(true);
    let empty = dev.read_texture(r.primary_texture()).unwrap().data;
    for row in &args[3..] {
        let mut a = row.split(',');
        let kind = a.next().unwrap();
        let z = a.map(|x| x.parse::<usize>().unwrap()).collect::<Vec<_>>();
        let (q, n, c, parts, frames) = (z[0] as u32, z[1], z[2] as u32, z[3], z[4]);
        dev.poll(true);
        r.clear_world();
        r.clear_skinned();
        r.set_shadows(ShadowSettings {
            enabled: c > 0,
            resolution: 1024,
            cascades: c.max(1),
            max_distance: 60.,
            ..Default::default()
        });
        let mut m = ball(q);
        if kind == "split" {
            let verts = m
                .indices
                .iter()
                .map(|j| m.vertices[*j as usize])
                .collect::<Vec<_>>();
            m.indices = (0..verts.len() as u32).collect();
            m.vertices = verts;
        }
        let cols = ((n as f32 * 3.1).sqrt().ceil() as usize)
            .max(1)
            .min(n.max(1));
        let rows = (n + cols - 1) / cols;
        let size = (20. / cols as f32).min(6.1 / rows.max(1) as f32);
        let palette = [Mat4::IDENTITY; 48];
        let instances = (0..n)
            .map(|k| {
                let col = k % cols;
                let row = k / cols;
                let x = 22.0 * ((col as f32 + 0.5) / cols as f32 - 0.5);
                let y = 12.8 * ((row as f32 + 0.5) / rows as f32 - 0.5);
                SkinnedInstance {
                    model: Mat4::from_translation(Vec3::new(x, y, 0.))
                        * Mat4::from_scale(Vec3::splat(size)),
                    skin: &palette,
                    tint: [1.; 4],
                }
            })
            .collect::<Vec<_>>();
        let tris = m.indices.len() / 3 * n;
        let verts = m.vertices.len() * n;
        let world = kind == "world";
        if world {
            let mut mesh = WorldMesh {
                vertices: Vec::with_capacity(verts * 10),
                indices: Vec::with_capacity(tris * 3),
            };
            for inst in &instances {
                let offset = (mesh.vertices.len() / 10) as u32;
                for v in &m.vertices {
                    let p = inst.model.transform_point3(Vec3::from_array(v.position));
                    mesh.vertices.extend_from_slice(&p.to_array());
                    mesh.vertices.extend_from_slice(&v.uv);
                    mesh.vertices.extend_from_slice(&v.normal);
                    mesh.vertices.extend_from_slice(&[0., 0.]);
                }
                mesh.indices.extend(m.indices.iter().map(|i| offset + *i));
            }
            let batches = (0..parts)
                .map(|p| MaterialBatch {
                    index_start: (3 * (tris * p / parts)) as u32,
                    index_count: (3 * (tris * (p + 1) / parts - tris * p / parts)) as u32,
                    texture: 0,
                    ..Default::default()
                })
                .collect::<Vec<_>>();
            r.set_world_batches(&mesh, std::slice::from_ref(&tex), &batches)
                .unwrap();
        } else if n > 0 {
            r.set_skinned_mesh(&m, &tex).unwrap();
        }
        let mut cpu = vec![];
        let mut sub = vec![];
        let mut gpu = vec![];
        let mut enc = vec![];
        let mut sh = vec![];
        let mut draws = vec![];
        let mut active = vec![];
        let mut start = Instant::now();
        let mut before = r.gpu_marks_report();
        for j in 0..frames + 24 {
            if j == 24 {
                dev.poll(true);
                before = r.gpu_marks_report();
                start = Instant::now();
            }
            let t = Instant::now();
            if !world && n > 0 {
                if kind == "separate" {
                    r.set_skinned_instances(&instances).unwrap();
                } else {
                    r.set_skinned_batch(&instances).unwrap();
                }
            }
            let f = r.frame(None).unwrap();
            dev.poll(!args[2].ends_with("pipe"));
            if j >= 24 {
                cpu.push(t.elapsed().as_secs_f64() * 1000.);
                sub.push(f.submit_ms);
                enc.push(f.encode_cpu_ms);
                draws.push(f.draw_calls as f64);
                let st = r.shadow_frame_stat();
                sh.push(st.triangles as f64);
                if f.gpu_frame_ms > 0. {
                    gpu.push(f.gpu_frame_ms);
                }
                active.push(f.views.len() as f64);
            }
        }
        dev.poll(true);
        let elapsed = start.elapsed().as_secs_f64() * 1000. / frames as f64;
        let marks = r
            .gpu_marks_report()
            .zip(before)
            .map(|(a, b)| {
                (
                    a.frames_harvested - b.frames_harvested,
                    a.frames_lost - b.frames_lost,
                    a.slots_missing - b.slots_missing,
                )
            })
            .unwrap_or_default();
        let final_image = dev.read_texture(r.primary_texture()).unwrap().data;
        let changed = empty
            .chunks_exact(4)
            .zip(final_image.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        println!("POLY {} {row} {tris} {verts} {changed} {:.0} {:.0} {:.0} {:.0} {:.4} {:.4} {:.4} {:.4} {:.4} {:.4} {} {} {} {} {:.4} {:.4}",w,quant(&active,50),quant(&draws,50),quant(&sh,50),quant(&sh,95),elapsed,quant(&cpu,95),quant(&enc,50),quant(&gpu,50),quant(&gpu,95),quant(&gpu,99),gpu.len(),marks.0,marks.1,marks.2,quant(&cpu,50),quant(&sub,50));
    }
}
