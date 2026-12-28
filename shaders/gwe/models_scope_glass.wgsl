#include "scope_material.wgsl"

// Looking into convex coated glass from the front. Mirror RearView
// horizontally and bend the reflection near the rim of the ocular.
@fragment
fn fs_main(in: LensVertex) -> @location(0) vec4<f32> {
    let p = (in.uv - vec2<f32>(0.5)) * vec2<f32>(-2.0, 2.0);
    let r2 = dot(p, p);
    let uv = vec2<f32>(0.5) + p * (0.32 + 0.16 * r2);
    let scene = textureSample(camera_color, linear_sampler, uv).rgb;
    // The OGF lens diffuse is uploaded as RGBA8 UNORM. Keep its tint
    // and wear in linear space underneath the view-dependent reflection.
    let glass = textureSample(surface_map, linear_sampler, in.uv).rgb;
    let fresnel = 0.32 + 0.32 * r2 * r2;
    let coating = vec3<f32>(0.67, 0.90, 0.96);
    let reflection = mix(glass * glass, scene * coating, fresnel);
    return vec4<f32>(reflection * (1.0 - smoothstep(0.91, 1.0, r2)), 1.0);
}
