struct QuadUniform {
    rect: vec4<f32>,
};
@group(0) @binding(0) var<uniform> quad: QuadUniform;
@group(0) @binding(1) var tex: texture_2d<f32>;
@group(0) @binding(2) var tex_sampler: sampler;

struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0),
    );
    let p = corners[vi];
    var out: VsOut;
    out.clip = vec4<f32>(quad.rect.x + p.x * quad.rect.z, quad.rect.y - p.y * quad.rect.w, 0.0, 1.0);
#if optic
    // rect.xy carries the measured aperture scale for this variant.
    out.clip = vec4<f32>(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.0, 1.0);
#endif
    out.uv = p;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(tex, tex_sampler, in.uv);
}

#if optic
// The clear region is not square even when the DDS dimensions are.
// Fit the circle by the shorter screen side. Measure the actual output
// pixels, including after a resize or a change in render scale.
@fragment
fn fs_optic(in: VsOut) -> @location(0) vec4<f32> {
    let height = 1.0 / max(fwidth(in.uv.y), 1e-7);
    let width = 1.0 / max(fwidth(in.uv.x), 1e-7);
    let p = (in.uv - vec2<f32>(0.5)) * vec2<f32>(width, height) / min(width, height);
    let uv = p * quad.rect.xy + vec2<f32>(0.5);
    let mask = textureSampleLevel(tex, tex_sampler, clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0)), 0.0);
    // Fade into the housing before extending the sides on ultrawide screens.
    let rim = smoothstep(0.44, 0.59, length(p));
    return mix(mask, vec4<f32>(0.0, 0.0, 0.0, 1.0), rim);
}
#endif
