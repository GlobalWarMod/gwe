struct ShadowBatchUniform {
    view_proj: mat4x4<f32>,
    bones: vec4<u32>,
};
@group(0) @binding(0) var<uniform> light_pass: ShadowBatchUniform;

struct BatchInstance {
    model: mat4x4<f32>,
    tint: vec4<f32>,
};
@group(1) @binding(0) var<storage, read> instances: array<BatchInstance>;
@group(1) @binding(1) var<storage, read> skin: array<mat4x4<f32>>;
// The draw's first instance points into this view/LOD/cascade's compact list.
@group(1) @binding(2) var<storage, read> visible_instances: array<u32>;

struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(3) bones: vec4<u32>,
    @location(4) weights: vec4<f32>,
};

@vertex
fn vs_main(in: VsIn, @builtin(instance_index) instance_index: u32) -> @builtin(position) vec4<f32> {
    var w = in.weights;
    let wsum = w.x + w.y + w.z + w.w;
    if (wsum > 1e-6) {
        w = w / wsum;
    } else {
        w = vec4<f32>(1.0, 0.0, 0.0, 0.0);
    }
    let actor = visible_instances[instance_index];
    let inst = instances[actor];
    let bones = light_pass.bones.x;
    let last = select(0u, bones - 1u, bones > 0u);
    let base = actor * max(bones, 1u);
    let b0 = min(in.bones.x, last);
    let b1 = min(in.bones.y, last);
    let b2 = min(in.bones.z, last);
    let b3 = min(in.bones.w, last);
    let p = vec4<f32>(in.pos, 1.0);
    let skinned_p = skin[base + b0] * p * w.x + skin[base + b1] * p * w.y + skin[base + b2] * p * w.z + skin[base + b3] * p * w.w;
    let world = inst.model * vec4<f32>(skinned_p.xyz, 1.0);
    return light_pass.view_proj * world;
}
