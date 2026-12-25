// Alpha-tested shadow caster for per-instance skinned meshes (cutout
// skinned NPC/skin materials, e.g. a body strip with alpha holes).
//
// Same light transform and GPU vertex skinning as `shadow_skinned.wgsl`
// (group 0 = shadow pass uniform, group 1 = the existing per-instance skin
// bind group: model/tint uniform + palette storage), extended with the base
// UV and a fragment stage that samples the skinned mesh's material base
// texture (group 2: binding 0 = texture, binding 1 = repeat sampler, same
// slot semantics as the world alpha-test shadow shader's group 1) and
// discards cut-out texels below the same 0.5 cutoff as `world.wgsl` /
// `shadow_alpha.wgsl`. Opaque skinned meshes keep using the depth-only
// `shadow_skinned.wgsl` pipeline, so they pay no extra texture fetch.
struct ShadowPassUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> light_pass: ShadowPassUniform;

struct InstanceUniform {
    model: mat4x4<f32>,
    tint: vec4<f32>,
};
@group(1) @binding(0) var<uniform> inst: InstanceUniform;
@group(1) @binding(1) var<storage, read> skin: array<mat4x4<f32>>;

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
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    var w = in.weights;
    let wsum = w.x + w.y + w.z + w.w;
    if (wsum > 1e-6) {
        w = w / wsum;
    } else {
        w = vec4<f32>(1.0, 0.0, 0.0, 0.0);
    }
    let count = arrayLength(&skin);
    let last = select(0u, count - 1u, count > 0u);
    let b0 = min(in.bones.x, last);
    let b1 = min(in.bones.y, last);
    let b2 = min(in.bones.z, last);
    let b3 = min(in.bones.w, last);
    let p = vec4<f32>(in.pos, 1.0);
    let skinned_p = skin[b0] * p * w.x + skin[b1] * p * w.y + skin[b2] * p * w.z + skin[b3] * p * w.w;
    let world = inst.model * vec4<f32>(skinned_p.xyz, 1.0);
    out.clip = light_pass.view_proj * light_pass.model * world;
    out.uv = in.uv;
    return out;
}

@fragment
fn fs_main(in: VsOut) {
    if (textureSample(tex, tex_sampler, in.uv).a < SHADOW_ALPHA_CUTOFF) {
        discard;
    }
}
