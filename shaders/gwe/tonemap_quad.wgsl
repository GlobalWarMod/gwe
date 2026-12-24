struct TonemapQuadUniform {
    rect: vec4<f32>,
    tonemap: vec4<f32>,
};
@group(0) @binding(0) var<uniform> quad: TonemapQuadUniform;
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
    out.uv = p;
    return out;
}

// Same curves as `tonemap_color` in `ENV_STRUCT`: `mode` = 0 none, 1 Reinhard,
// 2 ACES, 3 X-Ray white-point 1.7. `none` keeps `c * exposure` (clamped by the LDR target).
fn tonemap_hdr(c: vec3<f32>, exposure: f32, mode: f32) -> vec3<f32> {
    // Same rule as the legacy in-shader tonemap: a non-positive exposure
    // falls back to 1.0 (the `--exposure 0` case).
    let exp = select(1.0, exposure, exposure > 0.0);
    if (mode < 0.5) {
        return c * exp;
    }
    let x = max(c, vec3<f32>(0.0, 0.0, 0.0)) * exp;
    if (mode < 1.5) {
        return clamp(x / (vec3<f32>(1.0, 1.0, 1.0) + x), vec3<f32>(0.0, 0.0, 0.0), vec3<f32>(1.0, 1.0, 1.0));
    }
    if (mode > 2.5) {
        // X-Ray `tonemap()` (`common_functions.h`): white intensity 1.7.
        return clamp(x * (vec3<f32>(1.0, 1.0, 1.0) + x / vec3<f32>(2.89, 2.89, 2.89)) / (x + vec3<f32>(1.0, 1.0, 1.0)), vec3<f32>(0.0, 0.0, 0.0), vec3<f32>(1.0, 1.0, 1.0));
    }
    let a = 2.51;
    let b = 0.03;
    let cc = 2.43;
    let d = 0.59;
    let e = 0.14;
    let mapped = (x * (a * x + vec3<f32>(b, b, b)))
        / (x * (cc * x + vec3<f32>(d, d, d)) + vec3<f32>(e, e, e));
    return clamp(mapped, vec3<f32>(0.0, 0.0, 0.0), vec3<f32>(1.0, 1.0, 1.0));
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let c = textureSample(tex, tex_sampler, in.uv);
    return vec4<f32>(tonemap_hdr(c.rgb, quad.tonemap.x, quad.tonemap.y), c.a);
}
