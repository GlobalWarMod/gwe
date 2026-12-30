//! Test-only visibility probe. Normal builds do not compile this module.
//!
//! Replay the actual resolved opaque/alpha-test ranges with the same world
//! buffers, matrices and material samplers. A separate pass splits each run
//! at the original visual boundaries and records ID + 1 and device depth.
//! Colour (including transparency), CSM and composite are read directly from
//! the production frame. The routes use static geometry without cutaway.

use super::*;

#[path = "hiz_probe.rs"]
mod hiz_probe;

const ID_SHADER: &str = r#"
struct World {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
    cam_pos: vec4<f32>,
};
struct Vertex {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) id: u32,
};
@group(0) @binding(0) var<uniform> obj: World;
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var tex_sampler: sampler;
@group(1) @binding(4) var<uniform> material: vec4<f32>;

@vertex
fn vs(@location(0) pos: vec3<f32>, @location(1) uv: vec2<f32>,
      @builtin(instance_index) id: u32) -> Vertex {
    let world = obj.model * vec4<f32>(pos, 1.0);
    return Vertex(obj.view_proj * world, uv, id);
}
@fragment
fn fs(in: Vertex) -> @location(0) f32 {
    let base = textureSample(tex, tex_sampler, in.uv);
    if (material.z > 0.5 && material.z < 1.5 && base.a < 0.5) {
        discard;
    }
    return f32(in.id + 1u);
}
"#;

pub struct VisibilityProbe {
    pipeline: Pipeline,
    /// (index start, exclusive end, visual ID) sorted by index start.
    spans: Vec<(u32, u32, u32)>,
    pyramids: Vec<crate::depth_pyramid::DepthPyramid>,
    targets: Vec<(TextureResource, TextureResource)>,
}

pub struct ViewCapture {
    /// H4 diagnostic only. An actor qualifies only if every active part is hidden.
    pub occluded_actors: Vec<u64>,
    pub scene: Vec<u8>,
    pub ids: Vec<u8>,
    pub depth: Vec<u8>,
    pub shadows: Vec<Vec<u8>>,
}

pub struct Capture {
    pub views: Vec<ViewCapture>,
    pub composite: Vec<u8>,
}

impl VisibilityProbe {
    pub fn new(renderer: &Renderer, mut spans: Vec<(u32, u32, u32)>) -> Result<Self, RhiError> {
        let device = &renderer.device;
        spans.sort_unstable();
        assert!(!spans.is_empty());
        // All integer IDs + 1 must be exactly representable in R32Float.
        assert!(spans.iter().all(|&(s, e, id)| s < e && id < 1 << 24));
        assert!(spans.windows(2).all(|p| p[0].1 <= p[1].0));
        let shader = device.create_shader(&ShaderDesc {
            label: "visibility-probe".into(),
            source: rhi::ShaderSource::Wgsl(ID_SHADER.into()),
        })?;
        let pipeline = device.create_pipeline(&PipelineDesc {
            label: "visibility-id-depth".into(),
            layout: vec![
                renderer.world_layout.clone(),
                renderer.world_texture_layout.clone(),
            ],
            vertex: VertexState {
                shader: shader.clone(),
                entry_point: "vs".into(),
                buffers: vec![VertexBufferLayout {
                    stride: WORLD_VERTEX_STRIDE,
                    step_mode: VertexStepMode::Vertex,
                    attributes: vec![
                        VertexAttribute {
                            location: 0,
                            offset: 0,
                            format: VertexFormat::Float32x3,
                        },
                        VertexAttribute {
                            location: 1,
                            offset: 12,
                            format: VertexFormat::Float32x2,
                        },
                    ],
                }],
            },
            fragment: Some(FragmentState {
                shader,
                entry_point: "fs".into(),
                targets: vec![ColorTargetState {
                    format: Format::R32Float,
                    blend: BlendMode::Replace,
                }],
            }),
            primitive: PrimitiveDesc {
                cull: CullMode::None,
                ..Default::default()
            },
            depth: Some(DepthStencilDesc {
                format: DEPTH_FORMAT,
                depth_write: true,
                depth_compare: CompareFunction::Less,
            }),
        })?;
        let mut targets = Vec::new();
        for view in &renderer.view_targets {
            let make = |name, format| {
                device.create_texture(&TextureDesc::new(
                    name,
                    view.width,
                    view.height,
                    format,
                    TextureUsage::RENDER_ATTACHMENT
                        | TextureUsage::COPY_SRC
                        | if format == DEPTH_FORMAT && device.capabilities().supports_depth_cull() {
                            TextureUsage::TEXTURE_BINDING
                        } else {
                            TextureUsage::NONE
                        },
                ))
            };
            targets.push((
                make("visual-id", Format::R32Float)?,
                make("visual-depth", DEPTH_FORMAT)?,
            ));
        }
        let mut pyramids = Vec::new();
        if device.capabilities().supports_depth_cull() {
            for (_,depth) in &targets {
                pyramids.push(crate::depth_pyramid::DepthPyramid::build(device.as_ref(),depth,TextureUsage::COPY_SRC)?);
            }
        }
        Ok(Self {
            pyramids,
            pipeline,
            spans,
            targets,
        })
    }

    /// Call immediately after rendering all views with shadows enabled.
    pub fn capture(&self, renderer: &Renderer) -> Result<Capture, RhiError> {
        let device = &renderer.device;
        let world = renderer
            .world
            .as_ref()
            .expect("probe requires an uploaded world");
        let mut encoder = device.begin_encoder("visibility-probe")?;
        for (vi, (ids, depth)) in self.targets.iter().enumerate() {
            let list = renderer
                .world_view_list(vi)
                .expect("missing world visibility list");
            let pass = RenderPassDesc {
                label: "visibility-probe",
                colors: vec![ColorAttachment {
                    view: ids.view(),
                    load: LoadOpColor::Clear(rhi::Color::rgb(0.0, 0.0, 0.0)),
                    store: StoreOp::Store,
                }],
                depth: Some(DepthAttachment {
                    view: depth.view(),
                    load: LoadOpDepth::Clear(1.0),
                    store: StoreOp::Store,
                }),
            };
            encoder.begin_render_pass(&pass, &mut |pe| {
                pe.set_pipeline(&self.pipeline);
                pe.set_vertex_buffer(0, &world.vb, 0);
                pe.set_index_buffer(&world.ib, IndexFormat::Uint32, 0);
                pe.set_bind_group(0, &world.view_bind_groups[vi], &[]);
                for i in 0..list.opaque_count() {
                    let r = list.opaque_range(i);
                    pe.set_bind_group(1, &world.materials[r.material as usize].bind_group, &[]);
                    let mut start = r.index_start;
                    let end = start + r.index_count;
                    let mut span = self.spans.partition_point(|s| s.1 <= start);
                    while start < end {
                        let (s, e, id) = self.spans[span];
                        assert_eq!(s, start, "unmapped or split visual at index {start}");
                        assert!(e <= end, "range ends inside visual {id}");
                        pe.draw_indexed(s..e, 0, id..id + 1);
                        span += 1;
                        start = e;
                    }
                }
            });
        }
        for pyramid in &self.pyramids {
            pyramid.record(encoder.as_mut())?;
        }
        device.submit(vec![encoder.finish()?])?;
        let read = |t: &TextureResource| device.read_texture(t.texture()).map(|v| v.data);
        let mut views = Vec::new();
        for (vi, (ids, depth)) in self.targets.iter().enumerate() {
            // A covered scope samples the primary cascades. Its own allocation
            // can still hold an older frame or have never been rendered.
            let shadows = renderer.shadow_gpu.cascade_textures[renderer.shadow_source(vi)]
                .iter()
                .map(read)
                .collect::<Result<Vec<_>, _>>()?;
            let pixels = read(depth)?;
            let mut occluded_actors = Vec::new();
            if device.capabilities().supports_depth_cull() {
                hiz_probe::compare(device.as_ref(), depth, &pixels, &self.pyramids[vi])?;
                if !renderer.crowd_actors.is_empty() {
                    let (w, h) = (depth.width(), depth.height());
                    let vp = renderer.views[vi].camera.view_proj(w as f32 / h as f32);
                    let oracle = hiz_probe::Oracle::new(&pixels, w, h);
                    for (i, actor) in renderer.crowd_actors.iter().enumerate() {
                        let mut hidden = 0;
                        for part in renderer.skinned.iter().chain(&renderer.skin_parts) {
                            let g = &part.geometry;
                            if g.mask & actor.mask != 0
                                && g.probe_bounds(i)
                                    .is_some_and(|(lo, hi)| oracle.hidden(vp, lo, hi))
                            {
                                hidden |= g.mask;
                            }
                        }
                        if actor.mask != 0 && hidden & actor.mask == actor.mask {
                            occluded_actors.push(actor.id);
                        }
                    }
                }
            }
            views.push(ViewCapture {
                occluded_actors,
                scene: read(&renderer.view_targets[vi].texture)?,
                ids: read(ids)?,
                depth: pixels,
                shadows,
            });
        }
        Ok(Capture {
            views,
            composite: device.read_texture(renderer.primary_texture())?.data,
        })
    }
}
