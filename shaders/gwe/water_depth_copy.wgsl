struct DepthCopyUniform {
    view_proj: mat4x4<f32>,
    inv_view_proj: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> dc: DepthCopyUniform;
@group(0) @binding(1) var scene_depth: texture_depth_2d;
#if water_ssr
@group(0) @binding(2) var opaque_hdr: texture_2d<f32>;
#endif

struct CopyOut {
    @location(0) depth: vec4<f32>,
#if water_ssr
    @location(1) color: vec4<f32>,
#endif
};

struct VsOut {
    @builtin(position) clip: vec4<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    var pts = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    var out: VsOut;
    out.clip = vec4<f32>(pts[vi], 0.0, 1.0);
    return out;
}

@fragment
fn fs_main(@builtin(position) pos: vec4<f32>) -> CopyOut {
    let coord = vec2<i32>(pos.xy);
    let dims = vec2<f32>(textureDimensions(scene_depth));
    let d = textureLoad(scene_depth, coord, 0);
    // Sky / untouched pixels (depth 1.0) keep a huge linear depth.
    var linear = 1.0e6;
    if (d < 0.999999) {
        let uv = pos.xy / max(dims, vec2<f32>(1.0, 1.0));
        let ndc = vec2<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
        let pw = dc.inv_view_proj * vec4<f32>(ndc, d, 1.0);
        let w = select(1.0, pw.w, abs(pw.w) > 1e-6);
        let world = pw.xyz / w;
        // Clip-space w of the perspective projection is the view depth.
        linear = (dc.view_proj * vec4<f32>(world, 1.0)).w;
    }
    var out: CopyOut;
    out.depth = vec4<f32>(max(linear, 0.0), 0.0, 0.0, 1.0);
#if water_ssr
    // Keep the opaque target immutable while Transparent blends into the view.
    out.color = textureLoad(opaque_hdr, coord, 0);
#endif
    return out;
}
