#include "scope_material.wgsl"

// ScopeLens is a square, narrow-FOV render of the same world. Do not
// tone map here: Primary's composite applies exposure once to both views.
@fragment
fn fs_main(in: LensVertex) -> @location(0) vec4<f32> {
    let uv = in.uv;
    let scene = textureSample(camera_color, linear_sampler, uv).rgb;
    let mark = textureSample(surface_map, linear_sampler, uv);
    let r = length(uv - vec2<f32>(0.5)) * 2.0;
    let rim = 1.0 - 0.87 * smoothstep(0.82, 1.0, r);
    let transmission = vec3<f32>(0.95, 0.99, 0.97);
    let glass = scene * transmission * rim;
    return vec4<f32>(mix(glass, mark.rgb, mark.a), 1.0);
}
