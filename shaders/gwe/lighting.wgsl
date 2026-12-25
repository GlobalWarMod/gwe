struct LightUniform {
    inv_view_proj: mat4x4<f32>,
    view: mat4x4<f32>,
    cam_pos: vec4<f32>,
    clear: vec4<f32>,
    params: vec4<f32>,
};
@group(0) @binding(0) var<uniform> light: LightUniform;
@group(0) @binding(1) var<uniform> env: EnvironmentUniform;
@group(0) @binding(2) var g0_tex: texture_2d<f32>;
@group(0) @binding(3) var g1_tex: texture_2d<f32>;
@group(0) @binding(4) var g2_tex: texture_2d<f32>;
@group(0) @binding(5) var depth_tex: texture_depth_2d;
#include "env.wgsl"
#include "tonemap_finish.wgsl"
#include "shadow_block.wgsl"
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
    let p = pts[vi];
    var out: VsOut;
    out.clip = vec4<f32>(p, 0.0, 1.0);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let coord = vec2<i32>(in.clip.xy);
    let d = textureLoad(depth_tex, coord, 0);
    if (d >= 1.0) {
        // No geometry: keep the cleared background colour (the sky pass, if
        // enabled, overwrites these pixels afterwards).
        return vec4<f32>(light.clear.rgb, 1.0);
    }
    let size = max(light.params.xy, vec2<f32>(1.0, 1.0));
    let ndc = vec2<f32>((in.clip.x / size.x) * 2.0 - 1.0, 1.0 - (in.clip.y / size.y) * 2.0);
    let wp = light.inv_view_proj * vec4<f32>(ndc, d, 1.0);
    let denom = select(1.0, wp.w, abs(wp.w) > 1e-9);
    let world_pos = wp.xyz / denom;
    let g0 = textureLoad(g0_tex, coord, 0);
    let g1 = textureLoad(g1_tex, coord, 0);
    let g2 = textureLoad(g2_tex, coord, 0);
    let n = safe_normalize(g1.xyz);
    let gloss = max(g0.a * 256.0, 1.0);
    // View-space depth (projection `clip.w` of the forward shaders).
    let depth = max(-(light.view * vec4<f32>(world_pos, 1.0)).z, 0.0);
    let l = safe_normalize(env.sun_dir.xyz);
    let ndl = max(dot(n, l), 0.0);
    let vis = shadow_visibility(world_pos, n, depth);
    let sun = env.sun_color.rgb * (env.sun_dir.w * ndl * vis);
    var color = g0.rgb * (g2.rgb + sun * g1.w);
    if (g2.a > 0.0) {
        let view_dir = safe_normalize(light.cam_pos.xyz - world_pos);
        let hv = safe_normalize(l + view_dir);
        let ndh = max(dot(n, hv), 0.0);
        let spec = pow(ndh, gloss) * g2.a * vis;
        color = color + env.sun_color.rgb * (env.sun_dir.w * spec * 0.85);
    }
    // Cloud shadow (`clouds.rs`): scales only the dynamic sun contribution
    // (`color - g0 * g2`), the static / ambient term `g0 * g2` stays.
    let cloud_vis = cloud_shadow_factor(world_pos, l);
    color = g0.rgb * g2.rgb + (color - g0.rgb * g2.rgb) * cloud_vis;
    let density = max(env.fog_color.w, 0.0);
    let fog = clamp(1.0 - exp(-density * depth), 0.0, 1.0);
    var fogged = mix(color, env.fog_color.rgb, fog);
    if (env.visual.z > 0.5) {
        // Height fog (plan 38 §2): analytic height profile + sun scatter.
        let to_p = world_pos - light.cam_pos.xyz;
        fogged = height_fog_mix(color, env, light.cam_pos.xyz, safe_normalize(to_p), length(to_p));
    }
    return vec4<f32>(finish_color(fogged, env), 1.0);
}
