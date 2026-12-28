#include "scope_material.wgsl"

// Looking into convex coated glass from the front. Mirror RearView
// horizontally and bend the reflection near the rim of the ocular.
@fragment
fn fs_main(in: LensVertex) -> @location(0) vec4<f32> {
    let p = (in.uv - vec2<f32>(0.5)) * vec2<f32>(-2.0, 2.0);
    let r2 = dot(p, p);
    let uv = vec2<f32>(0.5) + p * (0.32 + 0.16 * r2);
    let scene = textureSample(camera_color, linear_sampler, uv).rgb;
    let fresnel = 0.24 + 0.35 * r2 * r2;
    let coating = vec3<f32>(0.67, 0.90, 0.96);
    let reflection = scene * coating * fresnel + vec3<f32>(0.006, 0.012, 0.016);
    return vec4<f32>(reflection * (1.0 - smoothstep(0.91, 1.0, r2)), 1.0);
}
