struct BatchSceneUniform {
    view_proj: mat4x4<f32>,
    bones: vec4<u32>,
};
@group(0) @binding(0) var<uniform> scene: BatchSceneUniform;
@group(0) @binding(1) var albedo_tex: texture_2d<f32>;
@group(0) @binding(2) var albedo_sampler: sampler;
@group(0) @binding(3) var<uniform> env: EnvironmentUniform;

struct BatchInstance {
    model: mat4x4<f32>,
    tint: vec4<f32>,
};
@group(1) @binding(0) var<storage, read> instances: array<BatchInstance>;
@group(1) @binding(1) var<storage, read> skin: array<mat4x4<f32>>;
// The draw's first instance points into this view/LOD/cascade's compact list.
@group(1) @binding(2) var<storage, read> visible_instances: array<u32>;
#include "env.wgsl"
#include "finish_identity.wgsl"
struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) bones: vec4<u32>,
    @location(4) weights: vec4<f32>,
};
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) depth: f32,
    @location(3) @interpolate(flat) tint: vec4<f32>,
    @location(4) world_pos: vec3<f32>,
};
struct GbOut {
    @location(0) g0: vec4<f32>,
    @location(1) g1: vec4<f32>,
    @location(2) g2: vec4<f32>,
};

@vertex
fn vs_main(in: VsIn, @builtin(instance_index) instance_index: u32) -> VsOut {
    var out: VsOut;
    var w = in.weights;
    let wsum = w.x + w.y + w.z + w.w;
    if (wsum > 1e-6) {
        w = w / wsum;
    } else {
        w = vec4<f32>(1.0, 0.0, 0.0, 0.0);
    }
    let actor = visible_instances[instance_index];
    let inst = instances[actor];
    let bones = scene.bones.x;
    let last = select(0u, bones - 1u, bones > 0u);
    let base = actor * max(bones, 1u);
    let b0 = min(in.bones.x, last);
    let b1 = min(in.bones.y, last);
    let b2 = min(in.bones.z, last);
    let b3 = min(in.bones.w, last);
    let p = vec4<f32>(in.pos, 1.0);
    let n = vec4<f32>(in.normal, 0.0);
    let skinned_p = skin[base + b0] * p * w.x + skin[base + b1] * p * w.y + skin[base + b2] * p * w.z + skin[base + b3] * p * w.w;
    let skinned_n = skin[base + b0] * n * w.x + skin[base + b1] * n * w.y + skin[base + b2] * n * w.z + skin[base + b3] * n * w.w;
    let world = inst.model * vec4<f32>(skinned_p.xyz, 1.0);
    out.clip = scene.view_proj * world;
    out.uv = in.uv;
    out.normal = (inst.model * vec4<f32>(skinned_n.xyz, 0.0)).xyz;
    out.depth = max(out.clip.w, 0.0);
    out.tint = inst.tint;
    out.world_pos = world.xyz;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> GbOut {
    let albedo = textureSample(albedo_tex, albedo_sampler, in.uv);
    var o: GbOut;
    o.g0 = vec4<f32>(albedo.rgb * in.tint.rgb, 0.0);
    o.g1 = vec4<f32>(safe_normalize(in.normal), 1.0);
    // Negative alpha encodes the first opaque floor hit as RGB8.
    var indirect = env.ambient.rgb;
    if (in.tint.a < 0.0) {
        let floor_light = unpack4x8unorm(u32(-in.tint.a)).rgb;
        let facing = 0.5 - 0.5 * o.g1.y;
        indirect += floor_light * facing * 0.25;
    }
    o.g2 = vec4<f32>(indirect, 0.0);
    return o;
}
