struct ShadowUniform {
    mats: array<mat4x4<f32>, 4>,
    splits: vec4<f32>,
    params: vec4<f32>,
    params2: vec4<f32>,
    _pad: vec4<f32>,
};
@group({{group}}) @binding(0) var<uniform> shadow: ShadowUniform;
@group({{group}}) @binding(1) var shadow_map0: texture_depth_2d;
@group({{group}}) @binding(2) var shadow_map1: texture_depth_2d;
@group({{group}}) @binding(3) var shadow_map2: texture_depth_2d;
@group({{group}}) @binding(4) var shadow_map3: texture_depth_2d;

fn shadow_load(cascade: u32, coord: vec2<i32>) -> f32 {
    if (cascade == 0u) {
        return textureLoad(shadow_map0, coord, 0);
    }
    if (cascade == 1u) {
        return textureLoad(shadow_map1, coord, 0);
    }
    if (cascade == 2u) {
        return textureLoad(shadow_map2, coord, 0);
    }
    return textureLoad(shadow_map3, coord, 0);
}

// Returns the visibility of the sun at `world_pos` (1.0 = fully lit).
// Cascade selection by view depth, normal-offset + depth bias, manual PCF
// comparison against the depth textures (no sampler / compare sampler).
fn shadow_visibility(world_pos: vec3<f32>, normal: vec3<f32>, view_depth: f32) -> f32 {
    if (shadow.params.x < 0.5) {
        return 1.0;
    }
    let cascades = u32(shadow.params2.x);
    let res = i32(shadow.params2.y);
    let radius = i32(shadow.params2.z);
    let depth_bias = shadow.params.y;
    let normal_bias = shadow.params.z;
    let strength = shadow.params.w;

    var c: u32 = 0u;
    if (view_depth >= shadow.splits.x) {
        c = 1u;
    }
    if (view_depth >= shadow.splits.y) {
        c = 2u;
    }
    if (view_depth >= shadow.splits.z) {
        c = 3u;
    }
    if (c >= cascades || view_depth >= shadow.splits.w) {
        return 1.0;
    }
    let n = safe_normalize(normal);
    let lc = shadow.mats[c] * vec4<f32>(world_pos + n * normal_bias, 1.0);
    if (lc.w <= 1e-6) {
        return 1.0;
    }
    let ndc = lc.xyz / lc.w;
    if (ndc.x < -1.0 || ndc.x > 1.0 || ndc.y < -1.0 || ndc.y > 1.0 || ndc.z < 0.0 || ndc.z > 1.0) {
        return 1.0;
    }
    let uv = vec2<f32>(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    let res_v = max(res, 1);
    let center = vec2<i32>(floor(uv * f32(res_v)));
    let max_coord = vec2<i32>(res_v - 1, res_v - 1);
    // Slope-scaled depth bias: surfaces facing away from the sun need more
    // depth slack (classic CSM slope bias), capped at 4x the constant bias.
    let ldir = safe_normalize(env.sun_dir.xyz);
    let ndl = clamp(dot(n, ldir), 0.0, 1.0);
    let slope = min(sqrt(max(1.0 - ndl * ndl, 0.0)) / max(ndl, 0.12), 2.0);
    let cmp_depth = ndc.z - depth_bias * (1.0 + 1.5 * slope);
    var sum = 0.0;
    var count = 0.0;
    for (var dy = -radius; dy <= radius; dy = dy + 1) {
        for (var dx = -radius; dx <= radius; dx = dx + 1) {
            let coord = clamp(center + vec2<i32>(dx, dy), vec2<i32>(0, 0), max_coord);
            let stored = shadow_load(c, coord);
            sum = sum + select(0.0, 1.0, cmp_depth <= stored);
            count = count + 1.0;
        }
    }
    let vis = sum / max(count, 1.0);
    return mix(1.0, vis, strength);
}
