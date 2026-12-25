// Weather effects v2 (plan 38 §2, `weather_fx.rs`): additive lightning bolt
// ribbons and sun / moon lens-flare glows. The quads are built on the CPU as
// a deterministic function of the animation clock and drawn in one indexed
// additive draw call per view (`weather-fx-pipeline`).
//
// Group 0: per-view `FxUniform` (`view_proj` + reserved params, 80 bytes).
// Vertex layout (44 B): `pos.xyz` (world), `uv.xy` (`x` = across `-1..1` for
// bolt ribbons, both axes `-1..1` for radial glows), `color.rgba` (`rgb` =
// tint, `a` = intensity), `misc.xy` (`x` = shape kind 0 = bolt ribbon /
// 1 = radial glow, `y` = core falloff exponent).
struct FxUniform {
    view_proj: mat4x4<f32>,
    params: vec4<f32>,
};
@group(0) @binding(0) var<uniform> fx: FxUniform;

struct FxIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) color: vec4<f32>,
    @location(3) misc: vec2<f32>,
};
struct FxOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) misc: vec2<f32>,
};

@vertex
fn vs_main(in: FxIn) -> FxOut {
    var out: FxOut;
    out.clip = fx.view_proj * vec4<f32>(in.pos, 1.0);
    out.uv = in.uv;
    out.color = in.color;
    out.misc = in.misc;
    return out;
}

@fragment
fn fs_main(in: FxOut) -> @location(0) vec4<f32> {
    var a: f32;
    if (in.misc.x < 0.5) {
        // Lightning bolt ribbon: bright core + soft blue glow across the width.
        let across = clamp(1.0 - abs(in.uv.x), 0.0, 1.0);
        let core = pow(across, max(in.misc.y, 1.0));
        let glow = pow(across, 1.6) * 0.35;
        a = (core + glow) * in.color.a;
    } else {
        // Lens-flare radial glow: soft falloff from the quad centre.
        let r = clamp(1.0 - length(in.uv), 0.0, 1.0);
        a = pow(r, max(in.misc.y, 1.0)) * in.color.a;
    }
    return vec4<f32>(in.color.rgb * a, a);
}
