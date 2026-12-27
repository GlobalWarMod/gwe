// Alpha-tested shadow caster for the batched skinned path (all instances of
// the mesh in one draw call).
//
// Same light transform, instance addressing and GPU vertex skinning as
// `shadow_skinned_batch.wgsl` (group 0 = `{ view_proj, bones }`, group 1 =
// the existing batch storage bind group: instances + palettes), extended
// with the base UV and a fragment stage that samples the skinned mesh's
// material base texture (group 2: binding 0 = texture, binding 1 = repeat
// sampler) and discards cut-out texels below the same 0.5 cutoff as
// `world.wgsl` / `shadow_alpha.wgsl`. Opaque skinned meshes keep using the
// depth-only `shadow_skinned_batch.wgsl` pipeline (no extra texture fetch).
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

// Material base texture of the skinned mesh (dedicated group 2 layout
// `skin_alpha_layout`, created at `set_skinned_mesh`).
@group(2) @binding(0) var tex: texture_2d<f32>;
@group(2) @binding(1) var tex_sampler: sampler;

// Alpha-test cutoff (same threshold as `world.wgsl` AlphaTest and
// `shadow_alpha.wgsl`).
const SHADOW_ALPHA_CUTOFF: f32 = 0.5;

struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(3) bones: vec4<u32>,
    @location(4) weights: vec4<f32>,
};
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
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
    out.clip = light_pass.view_proj * world;
    out.uv = in.uv;
    return out;
}

@fragment
fn fs_main(in: VsOut) {
    if (textureSample(tex, tex_sampler, in.uv).a < SHADOW_ALPHA_CUTOFF) {
        discard;
    }
}
