// OGF optical surfaces use their authored texture coordinates and the
// exact weapon transform. They are never submitted to either secondary view.
struct LensVertex {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
}
@group(0) @binding(0) var<uniform> model_view_proj: mat4x4<f32>;
@group(0) @binding(1) var camera_color: texture_2d<f32>;
@group(0) @binding(2) var linear_sampler: sampler;
@group(0) @binding(3) var surface_map: texture_2d<f32>;

@vertex
fn vs_main(@location(0) pos: vec3<f32>, @location(1) uv: vec2<f32>) -> LensVertex {
    var out: LensVertex;
    out.clip = model_view_proj * vec4<f32>(pos, 1.0);
    out.uv = uv;
    return out;
}
