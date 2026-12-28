//! Optional H2 backend probe. The draw consumes GPU-written arguments
//! directly. Only the test reads pixels after submission.
use gwe_rhi::*;

#[test]
fn unavailable_features_leave_depth_culling_disabled() {
    let caps = Capabilities {
        compute_shaders: true,
        indirect: true,
        storage_r32float: true,
        sampled_depth: true,
        max_workgroup_invocations: 64,
        max_dispatch: 1,
        max_storage_binding: 20,
        max_bind_groups: 1,
        ..Default::default()
    };
    assert!(caps.supports_depth_cull());
    assert!(!Capabilities {
        compute_shaders: false,
        ..caps
    }
    .supports_depth_cull());
    assert!(!Capabilities {
        indirect: false,
        ..caps
    }
    .supports_depth_cull());
    assert!(!Capabilities {
        max_storage_binding: 16,
        ..caps
    }
    .supports_depth_cull());
}

#[test]
fn compute_controls_indexed_indirect_zero_n_zero() -> Result<(), RhiError> {
    let Ok(instance) = super::WgpuInstance::new() else {
        return Ok(());
    };
    let Ok(device) = instance.open_device(None, &DeviceDesc::default()) else {
        return Ok(());
    };
    if !device.capabilities().supports_depth_cull() {
        return Ok(());
    }
    eprintln!("compute + indirect on {:?}", device.adapter_info());
    let mut desc = TextureDesc::new(
        "probe mips",
        4,
        4,
        Format::R32Float,
        TextureUsage::TEXTURE_BINDING | TextureUsage::STORAGE_BINDING,
    );
    desc.mip_levels = 2;
    let texture = device.create_texture(&desc)?;
    let _mip = device.mip_view(&texture, 1)?;
    assert!(device.mip_view(&texture, 2).is_err());
    let target = device.create_texture(&TextureDesc::new(
        "probe",
        8,
        8,
        Format::Rgba8Unorm,
        TextureUsage::RENDER_ATTACHMENT | TextureUsage::COPY_SRC,
    ))?;
    let shader = device.create_shader(&ShaderDesc {
        label: "indirect probe".into(),
        source: ShaderSource::Wgsl(
            r#"
@group(0) @binding(0) var<storage, read_write> args: array<u32>;
@compute @workgroup_size(1)
fn cs_main(@builtin(num_workgroups) n: vec3<u32>, @builtin(workgroup_id) id: vec3<u32>) {
    if id.x != 0u { return; }
    args[0] = 3u;
    args[1] = n.x - 1u;
}
@vertex fn vs_main(@builtin(vertex_index) i: u32, @builtin(instance_index) j: u32)
    -> @builtin(position) vec4<f32> {
    let p = array(vec2(-1., -1.), vec2(3., -1.), vec2(-1., 3.));
    // Only the second instance contributes to the target.
    return vec4(p[i] + vec2(select(5., 0., j == 1u), 0.), 0., 1.);
}
@fragment fn fs_main() -> @location(0) vec4<f32> {
    return vec4(1., 0., 0., 1.);
}
"#
            .into(),
        ),
    })?;
    let layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
        label: "probe".into(),
        entries: vec![BindGroupLayoutEntry {
            binding: 0,
            visibility: ShaderStages::COMPUTE,
            ty: BindingType::StorageBufferReadWrite,
        }],
    })?;
    let args = device.create_buffer(&BufferDesc::new(
        "probe",
        20,
        BufferUsage::COPY_DST | BufferUsage::STORAGE | BufferUsage::INDIRECT,
    ))?;
    let index = device.create_buffer(&BufferDesc::new(
        "probe index",
        12,
        BufferUsage::COPY_DST | BufferUsage::INDEX,
    ))?;
    device.write_buffer(&index, 0, &[0, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0]);
    let groups = [device.create_bind_group(&BindGroupDesc {
        label: "probe".into(),
        layout: layout.clone(),
        entries: vec![BindGroupEntry {
            binding: 0,
            resource: BindingResource::StorageBuffer {
                buffer: args.clone(),
                offset: 0,
                size: 20,
            },
        }],
    })?];
    let compute = device.create_compute_pipeline(&shader, "cs_main", &[layout])?;
    let pipeline = device.create_pipeline(&PipelineDesc {
        label: "probe".into(),
        layout: vec![],
        vertex: VertexState {
            shader: shader.clone(),
            entry_point: "vs_main".into(),
            buffers: vec![],
        },
        fragment: Some(FragmentState {
            shader,
            entry_point: "fs_main".into(),
            targets: vec![ColorTargetState {
                format: Format::Rgba8Unorm,
                blend: BlendMode::Replace,
            }],
        }),
        primitive: PrimitiveDesc {
            topology: PrimitiveTopology::TriangleList,
            cull: CullMode::None,
            front_face: FrontFace::Ccw,
        },
        depth: None,
    })?;
    for n in [0, 2, 0] {
        let mut encoder = device.begin_encoder("probe")?;
        encoder.clear_buffer(&args)?;
        encoder.dispatch(&compute, &groups, [n + 1, 1, 1])?;
        encoder.begin_render_pass(
            &RenderPassDesc {
                label: "probe",
                colors: vec![ColorAttachment {
                    view: target.view(),
                    load: LoadOpColor::Clear(Color::rgb(0., 0., 0.)),
                    store: StoreOp::Store,
                }],
                depth: None,
            },
            &mut |pass| {
                pass.set_pipeline(&pipeline);
                pass.set_index_buffer(&index, IndexFormat::Uint32, 0);
                assert!(pass.draw_indexed_indirect(&args, 4).is_err());
                pass.draw_indexed_indirect(&args, 0).unwrap();
            },
        );
        device.submit(vec![encoder.finish()?])?;
        let image = device.read_texture(target.texture())?;
        assert_eq!(image.data[0], if n > 0 { 255 } else { 0 });
    }
    Ok(())
}
