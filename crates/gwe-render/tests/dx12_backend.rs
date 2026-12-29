//! Exercise a real DX12 device with the ordinary shader-cache setting.
#![cfg(target_os = "windows")]

use gwe_render::{shader_cache, shader_files, Renderer, RendererConfig};
use gwe_rhi::{DeviceDesc, RhiInstance};
use gwe_rhi_wgpu::{RenderBackend, WgpuInstance};

#[test]
fn dx12_uses_wgsl_with_the_shader_cache_enabled() {
    let instance = WgpuInstance::with_backend(RenderBackend::Dx12).expect("DX12 build");
    let device = match instance.open_device(None, &DeviceDesc::default()) {
        Ok(device) => device,
        Err(e) => {
            eprintln!("No DX12 device for the offscreen test: {e}");
            return;
        }
    };
    assert_eq!(device.adapter_info().backend, "Dx12");
    // A configured cache directory exercises the normal source-selection path.
    // No files should be written for the DX12 adapter.
    let root = std::env::temp_dir().join(format!("gwe-dx12-{}", std::process::id()));
    let options = shader_files::ShaderFileOptions {
        dir: Some(shader_files::canonical_shader_dir()),
        cache: true,
        sync: false,
        ..Default::default()
    };
    shader_files::init_shader_files(Some(&root), &options).unwrap();
    let mut renderer = Renderer::new(
        device.into(),
        RendererConfig {
            width: 128,
            height: 72,
            ..Default::default()
        },
    )
    .expect("DX12 renderer");
    let frame = renderer.frame(None).expect("DX12 offscreen frame");
    assert!(frame.views.iter().any(|v| v.rendered));
    assert_eq!(shader_cache::stats(), (0, 0, 0), "unexpected SPIR-V lookup");
}
