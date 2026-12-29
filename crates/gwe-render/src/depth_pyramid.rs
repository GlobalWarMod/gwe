//! Current-view max depth reduction for conventional depth (far = 1).
use gwe_rhi::*;

const REDUCE: &str = r#"
@group(0) @binding(0) var src: texture_depth_2d;
@group(0) @binding(1) var dst: texture_storage_2d<r32float, write>;
@compute @workgroup_size(8, 8)
fn reduce(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= textureDimensions(dst)) { return; }
    let size = textureDimensions(src);
    var far = 0.0;
    for (var y = 0u; y < 2u; y++) {
        for (var x = 0u; x < 2u; x++) {
            let p = id.xy * 2u + vec2<u32>(x, y);
            if all(p < size) {
                let d = textureLoad(src, vec2<i32>(p), 0);
                far = max(far, select(1.0, d, d >= 0.0 && d <= 1.0));
            }
        }
    }
    textureStore(dst, vec2<i32>(id.xy), vec4<f32>(far));
}
"#;

// Four independent 8x8 tiles per workgroup. Each lane consumes four
// adjacent pixels, so intermediate maxima never leave workgroup memory.
const TILE_MAX: &str = r#"
@group(0) @binding(0) var src: texture_depth_2d;
@group(0) @binding(1) var dst: texture_storage_2d<r32float, write>;
var<workgroup> partial: array<f32,64>;
@compute @workgroup_size(64)
fn reduce(@builtin(workgroup_id) g:vec3<u32>, @builtin(local_invocation_index) lane:u32) {
    let tile = g.xy * 2u + vec2<u32>((lane >> 4u) & 1u, lane >> 5u);
    let base = tile * 8u + 2u * vec2<u32>(lane & 3u, (lane >> 2u) & 3u);
    let size = textureDimensions(src);
    var far = 0.0;
    for (var y=0u; y<2u; y++) {
        for (var x=0u; x<2u; x++) {
            let p = base + vec2<u32>(x,y);
            if all(p < size) {
                let d = textureLoad(src, vec2<i32>(p), 0);
                far = max(far, select(1.0, d, d>=0.0 && d<=1.0));
            }
        }
    }
    partial[lane]=far;
    workgroupBarrier();
    if (lane & 15u)==0u && all(tile < textureDimensions(dst)) {
        for(var j=1u; j<16u; j++) { far=max(far,partial[lane+j]); }
        textureStore(dst,vec2<i32>(tile),vec4<f32>(far));
    }
}
"#;

/// Per-view resources tied to one immutable input texture. Rebuild whenever
/// the depth attachment is replaced, even if its dimensions are unchanged.
/// Recording never submits, waits for completion, or reads back on the CPU.
pub struct DepthPyramid {
    chain: Vec<TextureResource>,
    steps: Vec<(ComputePipeline, BindGroup, [u32; 3])>,
}

impl DepthPyramid {
    /// Input must be sampleable, single sample and use normal depth.
    pub fn new(device: &dyn Device, input: &TextureResource) -> Result<Self, RhiError> {
        Self::build(device, input, TextureUsage::NONE)
    }

    pub(crate) fn build(
        device: &dyn Device,
        input: &TextureResource,
        extra: TextureUsage,
    ) -> Result<Self, RhiError> {
        Self::build_impl(device, input, extra, false)
    }

    /// Compute only mip 3 for crowd draws, without two intermediate textures.
    pub(crate) fn tiles(
        device: &dyn Device,
        input: &TextureResource,
        extra: TextureUsage,
    ) -> Result<Self, RhiError> {
        Self::build_impl(device, input, extra, true)
    }

    fn build_impl(
        device: &dyn Device,
        input: &TextureResource,
        extra: TextureUsage,
        tiles: bool,
    ) -> Result<Self, RhiError> {
        if !device.capabilities().supports_depth_cull()
            || !matches!(input.format(), Format::Depth32Float | Format::R32Float)
            || input.width() == 0
            || input.height() == 0
        {
            return Err(RhiError::Unsupported("depth pyramid".into()));
        }
        let mut steps = Vec::new();
        let mut chain = Vec::<TextureResource>::new();
        let mut kernels = [None, None];
        loop {
            let src = chain.last().unwrap_or(input);
            let depth = src.format() == Format::Depth32Float;
            let stride = if tiles { 8 } else { 2 };
            let w = src.width().div_ceil(stride);
            let h = src.height().div_ceil(stride);
            let dst = device.create_texture(&TextureDesc::new(
                "H3 max",
                w,
                h,
                Format::R32Float,
                TextureUsage::TEXTURE_BINDING | TextureUsage::STORAGE_BINDING | extra,
            ))?;
            let slot = &mut kernels[depth as usize];
            if slot.is_none() {
                let kernel = if tiles { TILE_MAX } else { REDUCE };
                let source = if depth {
                    kernel.to_owned()
                } else {
                    kernel
                        .replace("texture_depth_2d", "texture_2d<f32>")
                        .replace("p), 0);", "p), 0).x;")
                };
                let shader = device.create_shader(&ShaderDesc {
                    label: "depth reduction".into(),
                    source: ShaderSource::Wgsl(source.into()),
                })?;
                let layout = device.create_bind_group_layout(&BindGroupLayoutDesc {
                    label: "depth reduction".into(),
                    entries: vec![
                        BindGroupLayoutEntry {
                            binding: 0,
                            visibility: ShaderStages::COMPUTE,
                            ty: if depth {
                                BindingType::Texture2DDepth
                            } else {
                                BindingType::Texture2DUnfilterable
                            },
                        },
                        BindGroupLayoutEntry {
                            binding: 1,
                            visibility: ShaderStages::COMPUTE,
                            ty: BindingType::StorageR32FloatWrite,
                        },
                    ],
                })?;
                let pipeline = device.create_compute_pipeline(
                    &shader,
                    "reduce",
                    std::slice::from_ref(&layout),
                )?;
                *slot = Some((pipeline, layout));
            }
            let (pipeline, layout) = slot.as_ref().unwrap();
            let group = device.create_bind_group(&BindGroupDesc {
                label: "depth reduction".into(),
                layout: layout.clone(),
                entries: vec![
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::Texture(src.clone()),
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Texture(dst.clone()),
                    },
                ],
            })?;
            let span = if tiles { 2 } else { 8 };
            steps.push((
                pipeline.clone(),
                group,
                [w.div_ceil(span), h.div_ceil(span), 1],
            ));
            chain.push(dst);
            if (w == 1 && h == 1) || tiles {
                break;
            }
        }

        Ok(Self { chain, steps })
    }

    /// Level zero here is already reduced by two, rounded up on each axis.
    pub fn levels(&self) -> &[TextureResource] {
        &self.chain
    }

    /// Dispatch after opaque depth is complete, before consuming this view.
    pub fn record(&self, encoder: &mut dyn CommandEncoder) -> Result<(), RhiError> {
        for (pipeline, group, grid) in &self.steps {
            encoder.dispatch(pipeline, std::slice::from_ref(group), *grid)?;
        }
        Ok(())
    }
}
