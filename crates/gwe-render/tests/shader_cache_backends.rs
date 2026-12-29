//! Forced-backend shader cache checks: cold, warm and corrupted-cache runs on
//! a real offscreen device (Vulkan / DX12). A backend or adapter that is not
//! available on this machine is skipped with a message, like
//! `dx12_backend.rs`.

use std::path::PathBuf;
use std::sync::Arc;

use gwe_render::{shader_cache, shader_files, Renderer, RendererConfig};
use gwe_rhi::{Device, DeviceDesc, RhiInstance};
use gwe_rhi_wgpu::{RenderBackend, WgpuInstance};

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "gwe-shader-cache-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn build_renderer(device: &Arc<dyn Device>) -> Renderer {
    Renderer::new(
        device.clone(),
        RendererConfig {
            width: 128,
            height: 72,
            ..Default::default()
        },
    )
    .expect("offscreen renderer")
}

fn stats() -> (u64, u64, u64) {
    shader_cache::stats()
}

#[test]
fn cold_warm_and_corrupt_cache_on_forced_backends() {
    for backend in [RenderBackend::Vulkan, RenderBackend::Dx12] {
        let instance = match WgpuInstance::with_backend(backend) {
            Ok(instance) => instance,
            Err(e) => {
                eprintln!("backend {} unavailable, skipping: {e}", backend.as_str());
                continue;
            }
        };
        let device: Arc<dyn Device> =
            match instance.open_device(None, &DeviceDesc::default()) {
                Ok(device) => device.into(),
                Err(e) => {
                    eprintln!("no {} adapter, skipping: {e}", backend.as_str());
                    continue;
                }
            };
        let root = temp_root(backend.as_str());
        let options = shader_files::ShaderFileOptions {
            dir: Some(shader_files::canonical_shader_dir()),
            cache: true,
            sync: false,
            ..Default::default()
        };
        shader_files::init_shader_files(Some(&root), &options).unwrap();
        let cache_dir = root.join(shader_files::CACHE_SUBDIR);

        // Cold: compiles the shaders; on Vulkan the SPIR-V entries are
        // written, on DX12 the WGSL path never touches the cache.
        let mut renderer = build_renderer(&device);
        let frame = renderer.frame(None).expect("cold offscreen frame");
        assert!(
            frame.views.iter().any(|v| v.rendered),
            "{}: cold frame produced no view",
            backend.as_str()
        );
        let (hits, misses, bytes) = stats();
        if backend == RenderBackend::Vulkan {
            assert_eq!(hits, 0, "cold run must not hit the cache");
            assert!(misses > 0, "cold run must compile shaders");
            assert!(bytes > 0, "cold run must write SPIR-V");
            assert!(cache_dir.is_dir(), "cache directory must exist");
            assert!(
                std::fs::read_dir(&cache_dir).unwrap().next().is_some(),
                "cache directory must contain entries"
            );
        } else {
            assert_eq!(
                (hits, misses, bytes),
                (0, 0, 0),
                "DX12 must be fed WGSL directly"
            );
        }
        drop(renderer);

        // Warm: the same adapter hits the persisted entries and rebuilds
        // nothing.
        let mut renderer = build_renderer(&device);
        let frame = renderer.frame(None).expect("warm offscreen frame");
        assert!(
            frame.views.iter().any(|v| v.rendered),
            "{}: warm frame produced no view",
            backend.as_str()
        );
        let (hits, misses, bytes) = stats();
        if backend == RenderBackend::Vulkan {
            assert!(hits > 0, "warm run must hit the cache");
            assert_eq!(misses, 0, "warm run must not rebuild shaders");
            // `bytes` counts SPIR-V served to the device on both hits and
            // misses, so a warm run with hits reports the cached payload size.
            assert!(bytes > 0, "warm run must serve cached SPIR-V");
        } else {
            assert_eq!(
                (hits, misses, bytes),
                (0, 0, 0),
                "DX12 must be fed WGSL directly"
            );
        }
        drop(renderer);

        // Corrupted cache: every cached payload/metadata is replaced with
        // garbage; the renderer must rebuild the entries and render a frame.
        if backend == RenderBackend::Vulkan {
            let mut corrupted = 0usize;
            for entry in std::fs::read_dir(&cache_dir).unwrap() {
                let path = entry.unwrap().path();
                if matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("cache")
                ) {
                    std::fs::write(&path, b"{broken garbage").unwrap();
                    corrupted += 1;
                }
            }
            assert!(corrupted > 0, "expected cached shader entries to corrupt");
            shader_files::init_shader_files(Some(&root), &options).unwrap();
            let mut renderer = build_renderer(&device);
            let frame = renderer
                .frame(None)
                .expect("corrupt-cache offscreen frame");
            assert!(
                frame.views.iter().any(|v| v.rendered),
                "{}: corrupt-cache frame produced no view",
                backend.as_str()
            );
            let (hits, misses, bytes) = stats();
            assert_eq!(hits, 0, "corrupt entries must not be served");
            assert!(misses > 0, "corrupt entries must be rebuilt");
            assert!(bytes > 0, "rebuilt entries must be persisted");
            drop(renderer);
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
