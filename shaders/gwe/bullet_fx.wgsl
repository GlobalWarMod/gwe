// Bullet visual FX (render core, `bullet_fx.rs`): additive camera-facing
// tracer ribbons, muzzle flash stars and bullet impact dust / spark
// billboards built on the CPU per view (`build_bullet_fx_vertices`). Drawn in
// one indexed additive draw call per view after the scene / transparent pass
// (`bullet-fx-pipeline`), depth-tested against the scene depth with no depth
// write.
//
// Group 0: per-view `BulletFxUniform` (`view_proj` + reserved params, 80 B).
// Vertex layout (44 B): `pos.xyz` (world), `uv.xy` (tracer ribbon: `x` across
// `-1..1`, `y` `0` tail .. `1` head; billboards: both `-1..1`), `color.rgba`
// (`rgb` tint, `a` = faded intensity), `misc.xy` (`x` = kind `0` tracer / `1`
// muzzle flash / `2` impact, `y` = impact variant `0` dust puff / `1` sparks).
struct BulletFxUniform {
    view_proj: mat4x4<f32>,
    params: vec4<f32>,
};
@group(0) @binding(0) var<uniform> fx: BulletFxUniform;

struct BulletFxIn {
    @location(0) pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) color: vec4<f32>,
    @location(3) misc: vec2<f32>,
};
struct BulletFxOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) misc: vec2<f32>,
};

@vertex
fn vs_main(in: BulletFxIn) -> BulletFxOut {
    var out: BulletFxOut;
    out.clip = fx.view_proj * vec4<f32>(in.pos, 1.0);
    out.uv = in.uv;
    out.color = in.color;
    out.misc = in.misc;
    return out;
}

@fragment
fn fs_main(in: BulletFxOut) -> @location(0) vec4<f32> {
    var a: f32;
    var rgb: vec3<f32> = in.color.rgb;
    if (in.misc.x < 0.5) {
        // Tracer ribbon: hot core across the width, slightly brighter head.
        let across = clamp(1.0 - abs(in.uv.x), 0.0, 1.0);
        let core = pow(across, 2.0);
        let glow = across * 0.35;
        let along = mix(0.45, 1.0, clamp(in.uv.y, 0.0, 1.0));
        a = (core + glow) * along * in.color.a;
        rgb = mix(in.color.rgb, vec3<f32>(1.0, 1.0, 1.0), core * 0.55);
    } else if (in.misc.x < 1.5) {
        // Muzzle flash: bright radial glow plus a soft 4-point star.
        let r = length(in.uv);
        let glow = pow(clamp(1.0 - r, 0.0, 1.0), 2.0);
        let ray_x = clamp(1.0 - abs(in.uv.y) * 6.0, 0.0, 1.0) * clamp(1.0 - abs(in.uv.x), 0.0, 1.0);
        let ray_y = clamp(1.0 - abs(in.uv.x) * 6.0, 0.0, 1.0) * clamp(1.0 - abs(in.uv.y), 0.0, 1.0);
        a = clamp(glow + (ray_x + ray_y) * 0.65, 0.0, 1.0) * in.color.a;
        rgb = mix(in.color.rgb, vec3<f32>(1.0, 1.0, 1.0), glow * 0.6);
    } else {
        // Bullet impact: dust puff (`misc.y < 0.5`) or radial sparks.
        let r = length(in.uv);
        if (in.misc.y < 0.5) {
            let puff = pow(clamp(1.0 - r, 0.0, 1.0), 1.6);
            a = puff * 0.75 * in.color.a;
        } else {
            let ang = atan2(in.uv.y, in.uv.x);
            let spokes = abs(cos(ang * 4.0));
            let streak = clamp(1.0 - r, 0.0, 1.0) * pow(spokes, 6.0);
            let core = pow(clamp(1.0 - r * 2.2, 0.0, 1.0), 2.0);
            a = clamp(core + streak * 0.9, 0.0, 1.0) * in.color.a;
            rgb = mix(in.color.rgb, vec3<f32>(1.0, 0.95, 0.8), core * 0.5);
        }
    }
    return vec4<f32>(rgb * a, a);
}
