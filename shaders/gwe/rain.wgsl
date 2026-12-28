struct RainUniform {
    view_proj: mat4x4<f32>,
    params: vec4<f32>,
};
@group(0) @binding(0) var<uniform> rain: RainUniform;
@group(0) @binding(1) var rain_tex: texture_2d<f32>;
@group(0) @binding(2) var rain_sampler: sampler;
@group(0) @binding(3) var<uniform> env: EnvironmentUniform;
#include "env.wgsl"
// The shared environment chunk declares `shade_surface`, which calls
// `finish_color`; the rain streaks are already in display space and blend
// over the composited scene, so the streak shader leaves colours untouched.
#include "finish_identity.wgsl"
#include "rain_cover.wgsl"
struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) color: vec4<f32>,
};
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) depth: f32,
    @location(3) world_pos: vec3<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    out.clip = rain.view_proj * vec4<f32>(in.pos, 1.0);
    out.uv = in.uv;
    out.color = in.color;
    out.depth = max(out.clip.w, 0.0);
    out.world_pos = in.pos;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let t = textureSample(rain_tex, rain_sampler, in.uv);
    if (in.world_pos.y < rain_roof_height(in.world_pos)) {
        discard;
    }
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * max(in.depth, 0.0)), 0.0, 1.0);
    let rgb = mix(t.rgb * in.color.rgb, env.fog_color.rgb, fog);
    return vec4<f32>(rgb, clamp(t.a * in.color.a, 0.0, 1.0));
}
