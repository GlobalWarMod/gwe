// Alpha-tested shadow caster (world alpha-test batches: `flora\leaf_wave`,
// `def_aref[_v]`, `models\model_aref` foliage cross-cards).
//
// Same vertex transform as `shadow.wgsl` (`ShadowPassUniform`: light
// `view_proj` + object `model`), extended with the base UV and a fragment
// stage that samples the material base texture and discards cut-out texels.
// The cutoff is the same as the forward world shader (`world.wgsl` /
// `world_gbuffer.wgsl`: `base.a < 0.5` in the AlphaTest branch) so the cast
// shadow matches the visible leaf silhouette pixel for pixel.
//
// Group 0: shadow pass uniform (binding 0).
// Group 1: the existing world material bind group (`world_texture_layout`):
// binding 0 = base texture, binding 1 = repeat sampler (other slots unused).
struct ShadowPassUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> light_pass: ShadowPassUniform;
@group(1) @binding(0) var tex: texture_2d<f32>;
@group(1) @binding(1) var tex_sampler: sampler;

// Alpha-test reference of the opaque alpha-test world materials (same
// threshold as `world.wgsl` `if (base.a < 0.5) { discard; }`).
const SHADOW_ALPHA_CUTOFF: f32 = 0.5;

struct VsIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
};
struct VsOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(in: VsIn) -> VsOut {
    var out: VsOut;
    out.clip = light_pass.view_proj * light_pass.model * vec4<f32>(in.pos, 1.0);
    out.uv = in.uv;
    return out;
}

@fragment
fn fs_main(in: VsOut) {
    if (textureSample(tex, tex_sampler, in.uv).a < SHADOW_ALPHA_CUTOFF) {
        discard;
    }
}
