struct ShadowPassUniform {
    view_proj: mat4x4<f32>,
    model: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> light_pass: ShadowPassUniform;
struct VsIn {
    @location(0) pos: vec3<f32>,
};
@vertex
fn vs_main(in: VsIn) -> @builtin(position) vec4<f32> {
    return light_pass.view_proj * light_pass.model * vec4<f32>(in.pos, 1.0);
}
